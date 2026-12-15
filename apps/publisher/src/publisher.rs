use crate::{
    admission::Admission,
    audio, connection, delivery,
    encoding::{Codec, Encoder, Encoding, Metrics, Mode},
    preview::{self, Kind, Latest},
    quality::{MAX_BITRATE, RateControl, Settings, StreamPolicy},
    sources::{self, Source, SourceInfo, camera},
};
use anyhow::{Context, Result, bail};
use livekit::{
    options::{AudioEncoding, TrackPublishOptions, VideoCodec, VideoEncoderBackend, VideoEncoding},
    prelude::*,
    webrtc::{
        audio_source::{AudioSourceOptions, RtcAudioSource, native::NativeAudioSource},
        video_source::{RtcVideoSource, VideoResolution, native::NativeVideoSource},
    },
};
use std::{
    future::Future,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

const TRACK_NAME: &str = "PodeTelar screen";
const CAMERA_TRACK_NAME: &str = "PodeTelar camera";
const AUDIO_TRACK_NAME: &str = "PodeTelar application audio";

pub fn ended_video(event: &RoomEvent) -> Option<String> {
    match event {
        RoomEvent::LocalTrackUnpublished { publication, .. }
        | RoomEvent::TrackMuted {
            publication: TrackPublication::Local(publication),
            ..
        } if publication.kind() == TrackKind::Video => Some(publication.sid().to_string()),
        _ => None,
    }
}

#[derive(Default)]
pub(crate) struct CaptureCancellation(Mutex<Vec<Weak<AtomicBool>>>);

impl CaptureCancellation {
    pub(crate) fn register(&self) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut captures = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        captures.retain(|capture| capture.strong_count() > 0);
        captures.push(Arc::downgrade(&stop));
        stop
    }

    pub(crate) fn cancel(&self) {
        let captures = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for stop in captures.iter().filter_map(Weak::upgrade) {
            stop.store(true, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct CaptureStops {
    screen: CaptureCancellation,
    camera: CaptureCancellation,
}

impl CaptureStops {
    fn cancel(&self) {
        self.screen.cancel();
        self.camera.cancel();
    }
}

type Cancellation = Arc<CaptureStops>;

// Unlike queued commands, this signal can preempt a network join already being
// awaited. A cancelled stage retains ownership until it can release its result.
struct JoinCancellation(watch::Sender<u64>);
impl JoinCancellation {
    fn new() -> Self {
        Self(watch::channel(0).0)
    }
    fn cancel(&self) {
        self.0
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
    fn ticket(&self) -> JoinTicket {
        let receiver = self.0.subscribe();
        let generation = *receiver.borrow();
        JoinTicket {
            receiver,
            generation,
        }
    }
}

struct JoinTicket {
    receiver: watch::Receiver<u64>,
    generation: u64,
}
impl JoinTicket {
    async fn run<T, F, C, CF>(&self, future: F, cleanup: C) -> Result<Option<T>>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
        C: FnOnce(T) -> CF + Send + 'static,
        CF: Future<Output = ()> + Send + 'static,
    {
        let mut receiver = self.receiver.clone();
        if *receiver.borrow() != self.generation {
            return Ok(None);
        }
        let mut pending = tokio::spawn(future);
        let cancelled = async {
            while *receiver.borrow_and_update() == self.generation {
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        };
        let result = tokio::select! {
            result = &mut pending => Some(result.context("Room connection worker stopped.")?),
            _ = cancelled => None,
        };
        match result {
            Some(Ok(value)) if *self.receiver.borrow() == self.generation => Ok(Some(value)),
            Some(Ok(value)) => {
                tokio::spawn(cleanup(value));
                Ok(None)
            }
            Some(Err(_)) if *self.receiver.borrow() != self.generation => Ok(None),
            Some(Err(error)) => Err(error),
            None => {
                tokio::spawn(async move {
                    if let Ok(Ok(value)) = pending.await {
                        cleanup(value).await;
                    }
                });
                Ok(None)
            }
        }
    }
}

struct PendingAdmission(Option<Admission>);
impl Drop for PendingAdmission {
    fn drop(&mut self) {
        if let Some(admission) = self.0.take() {
            tokio::spawn(async move {
                admission.leave().await;
            });
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct SharingSelection {
    pub source_id: String,
    pub encoder: String,
    pub quality: Settings,
}

#[derive(Clone)]
pub struct Snapshot {
    pub profile_access: Option<Admission>,
    pub stream_policy: StreamPolicy,
    pub policy_notice: &'static str,
    pub connection: &'static str,
    pub room_name: String,
    pub error: String,
    pub busy: bool,
    pub operation: &'static str,
    pub sharing: bool,
    pub capture_pending: bool,
    pub camera_sharing: bool,
    pub camera_pending: bool,
    pub camera_mode: Option<Mode>,
    pub camera_feed: Option<Arc<crate::encoding::CameraFeed>>,
    pub sources: Vec<SourceInfo>,
    pub screen_recording_warning: bool,
    pub cameras: Vec<camera::Info>,
    pub refreshing_cameras: bool,
    pub cameras_ready: bool,
    pub camera_error: String,
    pub encoders: Vec<Encoder>,
    pub metrics: Metrics,
    pub audio: audio::Metrics,
    pub delivery: delivery::Metrics,
    pub mode: Option<Mode>,
    pub applications: Vec<audio::Application>,
    pub tiles: Vec<crate::playback::Tile>,
    pub participants: Vec<String>,
    pub participant_ids: Vec<(String, String)>,
    pub active_selection: Option<SharingSelection>,
    pub self_preview: Latest,
    pub capacity: crate::network::Capacity,
    pub can_test_connection: bool,
    pub testing_connection: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            profile_access: None,
            stream_policy: StreamPolicy::default(),
            policy_notice: "",
            connection: "disconnected",
            room_name: String::new(),
            error: String::new(),
            busy: false,
            operation: "",
            sharing: false,
            capture_pending: false,
            camera_sharing: false,
            camera_pending: false,
            camera_mode: None,
            camera_feed: None,
            sources: Vec::new(),
            screen_recording_warning: false,
            cameras: Vec::new(),
            refreshing_cameras: false,
            cameras_ready: false,
            camera_error: String::new(),
            encoders: Vec::new(),
            metrics: Metrics::default(),
            audio: audio::Metrics::default(),
            delivery: delivery::Metrics::default(),
            mode: None,
            applications: Vec::new(),
            tiles: Vec::new(),
            participants: Vec::new(),
            participant_ids: Vec::new(),
            active_selection: None,
            self_preview: Arc::default(),
            capacity: crate::network::Capacity::default(),
            can_test_connection: false,
            testing_connection: false,
        }
    }
}

impl Snapshot {
    pub fn joining(&self) -> bool {
        self.connection == "connecting"
            || (self.connection == "disconnected" && self.busy && self.operation == JOINING_ROOM)
    }

    pub fn any_sharing(&self) -> bool {
        self.sharing || self.camera_sharing
    }
}

const JOINING_ROOM: &str = "Joining room…";

pub enum Command {
    Join {
        invitation: String,
        name: String,
        route: connection::Route,
        account: Option<crate::account::Credential>,
        voice: Option<crate::following::Target>,
    },
    Start {
        source_id: String,
        encoder: String,
        audio: audio::Choice,
        exclusions: Vec<String>,
        quality: Settings,
    },
    Apply {
        source_id: String,
        encoder: String,
        audio: audio::Choice,
        exclusions: Vec<String>,
        quality: Settings,
    },
    StartCamera {
        device_id: String,
        quality: Settings,
        preferred_codec: Option<Codec>,
        preview_release: Option<crate::source_picker::CameraRelease>,
    },
    DownloadBudget {
        bps: Option<u64>,
    },
    MeasureConnection,
    Watch {
        id: String,
        kind: preview::Kind,
        enabled: bool,
    },
    Stop,
    StopCamera,
    Leave,
    RefreshSources,
    RefreshCameras {
        preview_release: Option<crate::source_picker::CameraRelease>,
    },
    Shutdown,
}

pub struct Controller {
    commands: mpsc::Sender<QueuedCommand>,
    snapshot: Arc<Mutex<Snapshot>>,
    cancellation: Cancellation,
    join_cancellation: JoinCancellation,
    shutdown: Arc<Shutdown>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Shutdown {
    requested: AtomicBool,
    finished: AtomicBool,
    wake: tokio::sync::Notify,
}

impl Shutdown {
    fn request(&self) {
        if !self.requested.swap(true, Ordering::AcqRel) {
            self.wake.notify_waiters();
        }
    }

    async fn wait(&self) {
        let notified = self.wake.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.requested.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

struct WorkerCompletion(Arc<Shutdown>);
impl Drop for WorkerCompletion {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::Release);
    }
}

struct QueuedCommand {
    command: Command,
    capture: Option<Arc<AtomicBool>>,
    join: Option<JoinTicket>,
}

fn update(snapshot: &Mutex<Snapshot>, apply: impl FnOnce(&mut Snapshot)) {
    if let Ok(mut state) = snapshot.lock() {
        apply(&mut state);
    }
}

impl Controller {
    pub fn new() -> Self {
        Self::start(false)
    }

    pub fn for_local_media_qualification() -> Self {
        Self::start(true)
    }

    fn start(local_media_only: bool) -> Self {
        let (commands, receiver) = mpsc::channel(8);
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let cancellation = Arc::new(CaptureStops::default());
        let state = snapshot.clone();
        let cancel = cancellation.clone();
        let shutdown = Arc::new(Shutdown::default());
        let closing = shutdown.clone();
        let worker = std::thread::Builder::new()
            .name("podetelar-room".into())
            .spawn(move || {
                let _completion = WorkerCompletion(closing.clone());
                #[cfg(any(windows, target_os = "macos"))]
                if gstreamer::init().is_err() {
                    drop(receiver);
                    update(&state, |state| {
                        state.busy = false;
                        state.error =
                            "Could not initialize the media runtime. Try reinstalling PodeTelar."
                                .into();
                    });
                    return;
                }
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => {
                        runtime.block_on(worker(receiver, state, cancel, closing, local_media_only))
                    }
                    Err(_) => update(&state, |state| {
                        state.error = "Could not start the publisher worker.".into()
                    }),
                }
            })
            .expect("publisher worker thread");
        Self {
            commands,
            snapshot,
            cancellation,
            join_cancellation: JoinCancellation::new(),
            shutdown,
            worker: Some(worker),
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }

    pub fn send(&self, command: Command) {
        if matches!(command, Command::Shutdown) {
            self.begin_shutdown();
            return;
        }
        if self.shutdown.requested.load(Ordering::Acquire) {
            return;
        }
        if matches!(
            command,
            Command::RefreshSources | Command::RefreshCameras { .. }
        ) {
            // Metadata refresh is best-effort and must not close the settings,
            // overwrite operation feedback, or allocate capture authority.
            let cameras = matches!(command, Command::RefreshCameras { .. });
            update(&self.snapshot, |state| {
                if cameras
                    && (state.refreshing_cameras || state.camera_pending || state.camera_sharing)
                {
                    return;
                }
                if self
                    .commands
                    .try_send(QueuedCommand {
                        command,
                        capture: None,
                        join: None,
                    })
                    .is_ok()
                    && cameras
                {
                    // The picker must stay closed even if the room worker has
                    // not begun probing the device yet.
                    state.refreshing_cameras = true;
                }
            });
            return;
        }
        if matches!(
            command,
            Command::Join { .. } | Command::Leave | Command::Shutdown
        ) {
            self.join_cancellation.cancel();
        }
        let join = matches!(command, Command::Join { .. }).then(|| self.join_cancellation.ticket());
        let operation = match &command {
            Command::Join { .. } => JOINING_ROOM,
            Command::Start { .. } | Command::StartCamera { .. } => "Starting your stream…",
            Command::Apply { .. } => "Applying stream settings…",
            Command::Stop | Command::StopCamera => "Stopping your stream…",
            Command::Leave => "Leaving the room…",
            Command::Shutdown => "Closing…",
            Command::RefreshSources => "Refreshing available sources…",
            Command::RefreshCameras { .. } => "Refreshing cameras…",
            Command::DownloadBudget { .. } => "Updating your watching allowance…",
            Command::MeasureConnection => "Measuring your connection…",
            Command::Watch { enabled: true, .. } => "Starting playback…",
            Command::Watch { enabled: false, .. } => "Stopping playback…",
        };
        let camera_pending = matches!(command, Command::StartCamera { .. });
        let capture_pending = matches!(command, Command::Start { .. } | Command::Apply { .. });
        // Register before enqueueing: Stop must also cancel capture work that
        // has not yet reached the room worker.
        let capture = if camera_pending {
            Some(self.cancellation.camera.register())
        } else {
            capture_pending.then(|| self.cancellation.screen.register())
        };
        match &command {
            Command::Stop => self.cancellation.screen.cancel(),
            Command::StopCamera => self.cancellation.camera.cancel(),
            Command::Join { .. } | Command::Leave | Command::Shutdown => self.cancel_capture(),
            _ => {}
        }
        // Publish pending state before the worker can report completion.
        update(&self.snapshot, |state| {
            if self.commands.is_closed() {
                return;
            }
            if self
                .commands
                .try_send(QueuedCommand {
                    command,
                    capture,
                    join,
                })
                .is_err()
            {
                state.error = "Publisher is busy. Try again shortly.".into();
            } else {
                state.busy = true;
                state.operation = operation;
                state.capture_pending |= capture_pending;
                state.camera_pending |= camera_pending;
                state.error.clear();
            }
        });
    }

    pub fn cameras_refreshing(&self) -> bool {
        self.snapshot
            .lock()
            .is_ok_and(|state| state.refreshing_cameras)
    }

    fn cancel_capture(&self) {
        self.cancellation.cancel();
    }

    pub fn begin_shutdown(&self) {
        self.join_cancellation.cancel();
        self.cancel_capture();
        self.shutdown.request();
    }

    pub fn shutdown_finished(&self) -> bool {
        self.worker.as_ref().map_or_else(
            || self.shutdown.finished.load(Ordering::Acquire),
            crate::worker::finished,
        )
    }

    #[cfg(any(test, feature = "ui-review"))]
    pub(crate) fn recording_for_test(state: Snapshot) -> (Self, impl FnMut() -> Option<Command>) {
        let (commands, mut receiver) = mpsc::channel::<QueuedCommand>(8);
        let shutdown = Arc::new(Shutdown::default());
        shutdown.finished.store(true, Ordering::Release);
        (
            Self {
                commands,
                snapshot: Arc::new(Mutex::new(state)),
                cancellation: Arc::default(),
                join_cancellation: JoinCancellation::new(),
                shutdown,
                worker: None,
            },
            move || receiver.try_recv().ok().map(|queued| queued.command),
        )
    }

    #[cfg(test)]
    pub(crate) fn pending_shutdown_for_test() -> (Self, impl Fn()) {
        let (commands, _) = mpsc::channel(8);
        let shutdown = Arc::new(Shutdown::default());
        let completed = shutdown.clone();
        (
            Self {
                commands,
                snapshot: Arc::default(),
                cancellation: Arc::default(),
                join_cancellation: JoinCancellation::new(),
                shutdown,
                worker: None,
            },
            move || completed.finished.store(true, Ordering::Release),
        )
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.begin_shutdown();
        // Paint fixtures must not let native initialization/cleanup outlive the harness.
        #[cfg(test)]
        crate::worker::drain_fixture(self.worker.take());
    }
}

#[derive(Clone)]
pub struct StreamConfig {
    pub source: Source,
    pub encoder: Encoder,
    pub quality: Settings,
    pub policy: StreamPolicy,
    pub audio: audio::Choice,
    pub exclusions: Vec<String>,
}
impl StreamConfig {
    fn kind(&self) -> Kind {
        if self.source.is_camera() {
            Kind::Camera
        } else {
            Kind::Screen
        }
    }

    fn resolve_mode(&self, codec: Codec) -> Result<Mode> {
        if self.source.is_camera() {
            camera::mode(&self.source.info, self.quality, codec, &self.policy)
        } else {
            self.policy.resolve(self.quality, &self.source.info, codec)
        }
    }

    fn negotiate(&mut self, room: &Room, preferred: &Encoder, available: &[Encoder]) -> Result<()> {
        let shared = crate::playback::room_codecs(room)
            .context("Waiting for every room member's hardware decoder capabilities. Update older apps and retry.")?;
        self.negotiate_codecs(shared, preferred, available)
    }
    fn negotiate_codecs(
        &mut self,
        shared: crate::codec_policy::Codecs,
        preferred: &Encoder,
        available: &[Encoder],
    ) -> Result<()> {
        let codec = shared.best(preferred.codec, |codec| available.iter().any(|encoder| {
            encoder.codec == codec && self.resolve_mode(codec).is_ok_and(|mode| encoder.supports(mode))
        })).context("No codec can be hardware encoded at this resolution/frame rate and hardware decoded by every room member.")?;
        self.encoder = available
            .iter()
            .filter(|encoder| {
                encoder.codec == codec
                    && self
                        .resolve_mode(codec)
                        .is_ok_and(|mode| encoder.supports(mode))
            })
            .min_by_key(|encoder| encoder.factory != preferred.factory)
            .context("No compatible hardware encoder is available.")?
            .clone();
        self.mode()?;
        Ok(())
    }
    fn live_mode(&self, current: &Self, mode: Mode) -> Result<Option<Mode>> {
        if current.source.info.id != self.source.info.id
            || current.encoder.factory != self.encoder.factory
            || current.encoder.codec != self.encoder.codec
            || current.audio != self.audio
            || current.exclusions != self.exclusions
            || current.quality.resolution != self.quality.resolution
            || current.quality.fps != self.quality.fps
            || !self.policy.allows_geometry(mode)
        {
            return Ok(None);
        }
        // Geometry remains the capture-start choice even if a window grew or
        // changed aspect ratio between starting capture and this bitrate edit.
        anyhow::ensure!(
            sources::validate(&self.source)
                && self.source.info.width >= mode.width
                && self.source.info.height >= mode.height,
            "Source is smaller than the active resolution. Stop and choose a smaller mode."
        );
        self.resolve_bitrate(mode).map(Some)
    }

    fn resolve_bitrate(&self, mode: Mode) -> Result<Mode> {
        if self.source.is_camera() {
            camera::validate_settings(self.quality)?;
            Ok(camera::with_bitrate(
                &self.policy,
                self.quality,
                self.encoder.codec,
                mode,
            ))
        } else {
            self.policy
                .with_bitrate(self.quality, self.encoder.codec, mode)
        }
    }
    pub fn mode(&self) -> Result<Mode> {
        let mode = self.resolve_mode(self.encoder.codec)?;
        anyhow::ensure!(
            self.encoder.supports(mode),
            "This resolution/frame rate is unavailable on the selected hardware encoder."
        );
        anyhow::ensure!(
            sources::validate(&self.source),
            "Refresh and select an available capture source."
        );
        Ok(mode)
    }
}
pub struct Stream {
    preferred_encoder: Encoder,
    available_encoders: Vec<Encoder>,
    preview_capture: preview::Capture,
    stop: StopOnDrop,
    task: JoinHandle<Result<Metrics>>,
    video: LocalVideoTrack,
    pub metrics: Arc<Mutex<Metrics>>,
    pub audio_metrics: Arc<Mutex<audio::Metrics>>,
    audio: Option<(JoinHandle<Result<audio::Metrics>>, LocalAudioTrack)>,
    previews: Latest,
    camera_feed: Option<Arc<crate::encoding::CameraFeed>>,
    preview_task: Option<JoinHandle<()>>,
    pub preview_uploads: Arc<AtomicU64>,
    pub delivery: Arc<Mutex<delivery::Metrics>>,
    delivery_task: JoinHandle<()>,
    demand_task: JoinHandle<()>,
    diagnostic_task: Option<JoinHandle<()>>,
    config: StreamConfig,
    rate: RateControl,
    pub mode: Mode,
}

struct StopOnDrop {
    flag: Arc<AtomicBool>,
    tracks: Vec<LocalTrack>,
}
impl StopOnDrop {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self {
            flag,
            tracks: Vec::new(),
        }
    }
    fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
        for track in &self.tracks {
            track.rtc_track().set_enabled(false);
        }
    }
}
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Stream {
    pub async fn update_policy(
        mut self,
        room: &Arc<Room>,
        admission: Admission,
        stop: Arc<AtomicBool>,
        policy: StreamPolicy,
    ) -> Result<(Self, &'static str)> {
        let mut config = self.config.clone();
        config.policy = policy;
        let before = self.mode;
        if config.policy.allows_geometry(before) {
            let next = config.resolve_bitrate(before)?;
            self.rate.set_resolved(next.bitrate);
            self.mode = next;
            self.config = config;
            let notice = if before.bitrate != next.bitrate {
                "The server updated this stream’s video bitrate."
            } else {
                ""
            };
            return Ok((self, notice));
        }
        if let Err(error) = config.mode() {
            let _ = self.stop(room).await;
            return Err(error);
        }
        Box::pin(self.fallback(room, admission, stop, config))
            .await
            .map(|active| {
                (
                    active,
                    "The server reduced this stream’s resolution or frame rate.",
                )
            })
    }

    pub fn policy(&self) -> &StreamPolicy {
        &self.config.policy
    }

    pub fn kind(&self) -> Kind {
        self.config.kind()
    }

    pub fn sid(&self) -> String {
        self.video.sid().to_string()
    }
    pub fn cancelled(&self) -> bool {
        self.stop.flag.load(Ordering::Acquire)
    }

    pub fn video_muted(&self) -> bool {
        self.video.is_muted()
    }

    pub fn encoder(&self) -> &Encoder {
        &self.config.encoder
    }
    pub fn preview_captures(&self) -> u64 {
        self.preview_capture.gate.captures()
    }

    pub async fn outbound_bytes(&self) -> Result<(u64, u64)> {
        async fn bytes(track: LocalTrack) -> Result<u64> {
            let stats = tokio::time::timeout(Duration::from_millis(500), track.get_stats())
                .await
                .context("Outbound media stats timed out.")??;
            Ok(stats
                .into_iter()
                .filter_map(|stat| match stat {
                    livekit::webrtc::stats::RtcStats::OutboundRtp(rtp) => Some(rtp.sent.bytes_sent),
                    _ => None,
                })
                .sum())
        }
        let audio = async {
            match &self.audio {
                Some((_, track)) => bytes(LocalTrack::Audio(track.clone())).await,
                None => Ok(0),
            }
        };
        tokio::try_join!(bytes(LocalTrack::Video(self.video.clone())), audio)
    }
    pub async fn start(
        room: &Arc<Room>,
        config: StreamConfig,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        Self::start_with_upload_cap(room, config, stop, None).await
    }
    pub async fn start_with_upload_cap(
        room: &Arc<Room>,
        mut config: StreamConfig,
        stop: Arc<AtomicBool>,
        upload_cap: Option<u64>,
    ) -> Result<Self> {
        let preferred = config.encoder.clone();
        config.negotiate(room, &preferred, &crate::encoding::encoders())?;
        let mut active =
            Self::start_with_preview(room, config, stop, upload_cap, preview::Capture::new())
                .await?;
        active.preferred_encoder = preferred;
        Ok(active)
    }
    async fn start_with_preview(
        room: &Arc<Room>,
        config: StreamConfig,
        stop: Arc<AtomicBool>,
        upload_cap: Option<u64>,
        preview_capture: preview::Capture,
    ) -> Result<Self> {
        let mut lease = StopOnDrop::new(stop.clone());
        let mode = config.mode()?;
        let source = config.source.clone();
        let camera = source.is_camera();
        let demand = (!camera).then(|| Arc::new(AtomicBool::new(false)));
        let video_demand = demand.clone();
        let encoder = config.encoder.clone();
        let cancelled = stop.clone();
        let rate = RateControl::new(mode.bitrate);
        rate.set_upload_cap(upload_cap);
        rate.set_viewer_cap(crate::playback::requested_cap(room, config.kind()));
        let encoding_rate = rate.clone();
        let capture = preview_capture.clone();
        let encoding = tokio::task::spawn_blocking(move || {
            Encoding::start_with_preview(
                &source,
                &encoder,
                mode,
                &cancelled,
                encoding_rate,
                capture,
                video_demand,
            )
        })
        .await
        .context("Capture worker stopped.")??;
        anyhow::ensure!(!stop.load(Ordering::Acquire), "Capture was cancelled.");
        let codec = encoder_codec(&encoding);
        let rate = encoding.rate();
        let previews = encoding.previews();
        let camera_feed = encoding.camera_feed.clone();
        let rtc_source = NativeVideoSource::new_encoded(VideoResolution {
            width: mode.width,
            height: mode.height,
        });
        let track = LocalVideoTrack::create_video_track(
            if camera {
                CAMERA_TRACK_NAME
            } else {
                TRACK_NAME
            },
            RtcVideoSource::Native(rtc_source.clone()),
        );
        lease.tracks.push(LocalTrack::Video(track.clone()));
        let video = track.clone();
        let outgoing = track.clone();
        let metrics = Arc::new(Mutex::new(Metrics::default()));
        let counters = metrics.clone();
        let cancel = stop.clone();
        // The pump owns capture before publication awaits the network. Stop and
        // terminal-room events can release devices while that request is pending.
        let task = tokio::task::spawn_blocking(move || {
            let result = encoding.run(Some(rtc_source), cancel.clone(), counters, None);
            outgoing.disable();
            cancel.store(true, Ordering::Release);
            result
        });
        let options = TrackPublishOptions {
            video_codec: codec,
            video_encoder: VideoEncoderBackend::PreEncoded,
            simulcast: false,
            source: if camera {
                TrackSource::Camera
            } else {
                TrackSource::Screenshare
            },
            stream: if camera {
                "camera".into()
            } else {
                String::new()
            },
            video_encoding: Some(VideoEncoding {
                // Keep the RTC transport ceiling stable across live bitrate edits.
                // The GPU encoder always obeys the user's smaller cap and BWE.
                max_bitrate: MAX_BITRATE,
                max_framerate: mode.fps as f64,
            }),
            ..Default::default()
        };
        let publication = tokio::time::timeout(
            Duration::from_secs(12),
            room.local_participant()
                .publish_track(LocalTrack::Video(track), options),
        )
        .await;
        let _publication = match publication {
            Ok(Ok(publication)) => publication,
            other => {
                stop.store(true, Ordering::Release);
                let _ = task.await;
                // A timed-out publication has ambiguous server state; close this
                // media identity before allowing another attempt.
                let _ = room.close().await;
                let _ = other;
                bail!("Media publication failed. Join the room again to retry.");
            }
        };
        let delivery = Arc::new(Mutex::new(delivery::Metrics::default()));
        let delivery_task = tokio::spawn(delivery::monitor(
            video.clone(),
            stop.clone(),
            delivery.clone(),
        ));
        let audio_choice = config.audio.clone();
        let exclusions = config.exclusions.clone();
        let demand_room = room.clone();
        let demand_stop = stop.clone();
        let demand_rate = rate.clone();
        let screen_demand = demand.clone();
        let demand_codec = config.encoder.codec;
        let kind = config.kind();
        let demand_task = tokio::spawn(async move {
            while !demand_stop.load(Ordering::Acquire) {
                let (wanted, cap) =
                    crate::playback::watcher_demand(&demand_room, kind, Some(demand_codec));
                if let Some(demand) = &screen_demand {
                    let wanted =
                        wanted && demand_room.connection_state() == ConnectionState::Connected;
                    // Keep the last encoder settings while idle. Apply the new
                    // viewer cap before reopening the encoder gate.
                    if wanted {
                        demand_rate.set_viewer_cap(cap);
                    }
                    demand.store(wanted, Ordering::Release);
                } else {
                    demand_rate.set_viewer_cap(cap);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        });
        let mut active = Self {
            stop: lease,
            task,
            video,
            metrics,
            audio_metrics: Arc::new(Mutex::new(audio::Metrics::default())),
            audio: None,
            previews,
            camera_feed,
            preview_task: None,
            preview_uploads: Arc::new(AtomicU64::new(0)),
            preferred_encoder: config.encoder.clone(),
            available_encoders: crate::encoding::encoders(),
            preview_capture,
            delivery,
            delivery_task,
            demand_task,
            diagnostic_task: None,
            config,
            rate,
            mode,
        };
        if !camera && audio_choice != audio::Choice::Off {
            let source = NativeAudioSource::new(AudioSourceOptions::default(), 48000, 2, 0);
            let track = LocalAudioTrack::create_audio_track(
                AUDIO_TRACK_NAME,
                RtcAudioSource::Native(source.clone()),
            );
            active.stop.tracks.push(LocalTrack::Audio(track.clone()));
            let outgoing = track.clone();
            let cancel = active.stop.flag.clone();
            let counters = active.audio_metrics.clone();
            let task = tokio::task::spawn_blocking(move || {
                let result = audio::run(
                    audio_choice,
                    exclusions,
                    cancel.clone(),
                    counters,
                    Some(source),
                    None,
                    demand,
                );
                outgoing.disable();
                cancel.store(true, Ordering::Release);
                result
            });
            let publication = tokio::time::timeout(
                Duration::from_secs(12),
                room.local_participant().publish_track(
                    LocalTrack::Audio(track.clone()),
                    TrackPublishOptions {
                        source: TrackSource::ScreenshareAudio,
                        audio_encoding: Some(AudioEncoding {
                            max_bitrate: 192_000,
                        }),
                        dtx: false,
                        ..Default::default()
                    },
                ),
            )
            .await;
            match publication {
                Ok(Ok(_publication)) => {
                    active.audio = Some((task, track));
                }
                _ => {
                    active.stop.cancel();
                    let _ = task.await;
                    let _ = active.stop(room).await;
                    let _ = room.close().await;
                    bail!("Audio publication failed. Join the room again to retry.");
                }
            }
        }
        Ok(active)
    }

    pub fn compatible_config(&self, room: &Room) -> Result<Option<StreamConfig>> {
        let Some(shared) = crate::playback::room_codecs(room) else {
            // A missing announcement cannot authorize a codec change.
            return Ok(None);
        };
        if shared.select(
            self.preferred_encoder.codec,
            Some(self.config.encoder.codec),
            |_| true,
        ) == Some(self.config.encoder.codec)
        {
            return Ok(None);
        }
        let mut config = self.config.clone();
        // Use the same capability snapshot for the decision and replacement.
        // A concurrently joining pending member must not turn this into an error.
        config.negotiate_codecs(shared, &self.preferred_encoder, &self.available_encoders)?;
        Ok((config.encoder.factory != self.config.encoder.factory).then_some(config))
    }

    pub async fn fallback(
        self,
        room: &Arc<Room>,
        admission: Admission,
        stop: Arc<AtomicBool>,
        config: StreamConfig,
    ) -> Result<Self> {
        let upload_cap = self.rate.upload_cap();
        let preferred_encoder = self.preferred_encoder.clone();
        let preview_capture = self.preview_capture.clone();
        let cached_preview = self.previews.lock().ok().and_then(|latest| latest.clone());
        let uploads = self.preview_uploads.clone();
        self.stop(room).await?;
        if let Ok(mut latest) = preview_capture.latest.lock() {
            *latest = cached_preview;
        }
        let mut replacement =
            Self::start_with_preview(room, config, stop, Some(upload_cap), preview_capture).await?;
        replacement.preferred_encoder = preferred_encoder;
        replacement.preview_uploads = uploads;
        replacement.start_previews(admission);
        Ok(replacement)
    }

    pub fn start_previews(&mut self, admission: Admission) {
        if self.diagnostic_task.is_none() {
            self.diagnostic_task = Some(tokio::spawn(crate::stream_diagnostics::sender(
                admission.clone(),
                self.video.clone(),
                self.stop.flag.clone(),
                self.metrics.clone(),
                self.delivery.clone(),
                self.rate.clone(),
                self.config.clone(),
                self.mode,
            )));
        }
        if self.preview_task.is_none() {
            self.preview_task = Some(tokio::spawn(preview::upload(
                admission,
                if self.config.source.is_camera() {
                    preview::Kind::Camera
                } else {
                    preview::Kind::Screen
                },
                self.previews.clone(),
                self.video.clone(),
                self.stop.flag.clone(),
                self.preview_uploads.clone(),
            )));
        }
    }

    /// Returns false when capture/publication must restart. Validation precedes
    /// any mutation, so an invalid edit cannot interrupt a working stream.
    pub fn apply_live(&mut self, config: &StreamConfig) -> Result<bool> {
        let Some(mode) = config.live_mode(&self.config, self.mode)? else {
            return Ok(false);
        };
        self.rate.set(mode.bitrate)?;
        self.mode = mode;
        self.config = config.clone();
        Ok(true)
    }

    pub fn finished(&self) -> bool {
        self.task.is_finished()
            || self
                .audio
                .as_ref()
                .is_some_and(|(task, _)| task.is_finished())
    }

    pub fn stop(self, room: &Room) -> impl Future<Output = Result<Metrics>> {
        self.stop_publication(room, false)
    }

    pub fn stop_ended_publication(self, room: &Room) -> impl Future<Output = Result<Metrics>> {
        self.stop_publication(room, true)
    }

    async fn stop_publication(self, room: &Room, already_ended: bool) -> Result<Metrics> {
        self.stop.cancel();
        if let Some(task) = self.diagnostic_task {
            task.abort();
        }
        self.demand_task.abort();
        self.delivery_task.abort();
        let _ = self.delivery_task.await;
        let captured = self
            .task
            .await
            .map_err(|_| anyhow::anyhow!("Capture worker stopped unexpectedly."))
            .and_then(|result| result);
        let mut audio_result = Ok(());
        let mut publication_ids = Vec::new();
        if let Some((task, track)) = self.audio {
            audio_result = match task.await {
                Ok(result) => result.map(|_| ()),
                Err(_) => Err(anyhow::anyhow!("Audio worker stopped unexpectedly.")),
            };
            publication_ids.push(track.sid());
        }
        let video_sid = self.video.sid();
        if !already_ended
            || room
                .local_participant()
                .track_publications()
                .contains_key(&video_sid)
        {
            publication_ids.push(video_sid);
        }
        let owned_ids: Vec<_> = self
            .stop
            .tracks
            .iter()
            .map(|track| track.rtc_track().id())
            .collect();
        // Both native pumps are released before network cleanup. The SDK drops
        // a publication from its local map before removing its RTC sender, so
        // an empty map is not proof that failed/timed-out removal succeeded.
        settle_publications(
            publication_ids
                .into_iter()
                .map(|sid| async move { unpublish(room, &sid).await }),
            || {
                room.connection_state() != ConnectionState::Connected
                    || room
                        .local_participant()
                        .track_publications()
                        .values()
                        .filter_map(|publication| publication.track())
                        .any(|track| owned_ids.contains(&track.rtc_track().id()))
            },
            async {
                let _ = room.close().await;
            },
        )
        .await;
        if let Some(task) = self.preview_task {
            let _ = task.await;
        }
        audio_result?;
        captured
    }
}

async fn unpublish(room: &Room, sid: &TrackSid) -> bool {
    match tokio::time::timeout(
        Duration::from_secs(5),
        room.local_participant().unpublish_track(sid),
    )
    .await
    {
        Ok(Ok(_)) => true,
        // A disabled-track event and Stop can own the same removal. The SDK
        // reports an absent local SID here. The first remover still handles any
        // actual RTC sender error and closes the session if necessary.
        Ok(Err(livekit::RoomError::Internal(reason))) if reason == "track not found" => true,
        _ => false,
    }
}

async fn settle_publications<R, C>(
    removals: impl IntoIterator<Item = R>,
    force_close: impl FnOnce() -> bool,
    close: C,
) where
    R: Future<Output = bool>,
    C: Future<Output = ()>,
{
    // Await every removal, even after one fails. There are at most two tracks,
    // and their individual deadlines bound the complete concurrent cleanup.
    let removed = futures_util::future::join_all(removals).await;
    if removed.into_iter().any(|success| !success) || force_close() {
        close.await;
    }
}

fn encoder_codec(encoding: &Encoding) -> VideoCodec {
    match encoding.codec() {
        Codec::Av1 => VideoCodec::AV1,
        Codec::H265 => VideoCodec::H265,
        Codec::H264 => VideoCodec::H264,
    }
}

struct JoinRoute {
    transport: connection::Route,
    local_media_only: bool,
}

struct Session {
    admission: Admission,
    room: Arc<Room>,
    cloudflare_turn: bool,
    events: JoinHandle<()>,
    policy: watch::Receiver<StreamPolicy>,
    policy_updates: JoinHandle<()>,
    ended_video: mpsc::Receiver<String>,
    expected_audio: Arc<AtomicBool>,
}

impl Session {
    async fn join(
        invitation: &str,
        identity: (
            &str,
            Option<crate::account::Credential>,
            Option<crate::following::Target>,
        ),
        route: JoinRoute,
        snapshot: Arc<Mutex<Snapshot>>,
        cancellation: Cancellation,
        recovery: Arc<AtomicU64>,
        ticket: JoinTicket,
    ) -> Result<Option<Self>> {
        let (name, account, voice) = identity;
        let invitation = invitation.to_owned();
        let name = name.to_owned();
        let Some(admission) = ticket
            .run(
                async move { Admission::join_target(&invitation, &name, account, voice).await },
                |admission| async move {
                    admission.leave().await;
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let mut pending_admission = PendingAdmission(Some(admission.clone()));
        let client = admission.clone();
        let Some((access, stream_policy)) = ticket
            .run(
                async move { tokio::try_join!(client.media_access(), client.stream_policy()) },
                |_| async {},
            )
            .await?
        else {
            return Ok(None);
        };
        if route.local_media_only {
            anyhow::ensure!(
                crate::admission::loopback_url(&access.server_url),
                "Dual-sharing qualification requires local media signaling."
            );
        }
        let Some(((room, mut events), cloudflare_turn)) = ticket
            .run(
                async move {
                    if let Some(options) = connection::cloudflare_options(access.cloudflare_turn)
                        && let Ok(Ok(connected)) = tokio::time::timeout(
                            Duration::from_secs(10),
                            Room::connect(&access.server_url, &access.token, options),
                        )
                        .await
                    {
                        return Ok((connected, true));
                    }
                    tokio::time::timeout(
                        Duration::from_secs(15),
                        Room::connect(
                            &access.server_url,
                            &access.token,
                            connection::options(route.transport),
                        ),
                    )
                    .await
                    .context("Media connection timed out.")?
                    .map(|connected| (connected, false))
                    .map_err(|_| anyhow::anyhow!("Could not connect to the media server."))
                },
                |((room, _), _)| async move {
                    let _ = room.close().await;
                },
            )
            .await?
        else {
            return Ok(None);
        };
        let room = Arc::new(room);
        let media_room = room.clone();
        let expected_audio = Arc::new(AtomicBool::new(false));
        let audio_expected = expected_audio.clone();
        let (ended_tx, ended_video) = mpsc::channel(16);
        let events = tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let Some(sid) = crate::publisher::ended_video(&event) {
                    let _ = ended_tx.try_send(sid);
                }
                match event {
                    RoomEvent::LocalTrackPublished {
                        publication, track, ..
                    }
                    | RoomEvent::LocalTrackRepublished {
                        publication, track, ..
                    } if !track.rtc_track().enabled()
                        && !unpublish(&media_room, &publication.sid()).await =>
                    {
                        let _ = media_room.close().await;
                    }
                    RoomEvent::Disconnected { .. } => {
                        cancellation.cancel();
                        update(&snapshot, |state| {
                            state.connection = "disconnected";
                            state.error = "Media disconnected. Join again to retry.".into();
                        });
                    }
                    RoomEvent::Reconnecting => {
                        recovery.fetch_add(1, Ordering::AcqRel);
                        update(&snapshot, |state| state.connection = "reconnecting")
                    }
                    RoomEvent::Reconnected => {
                        recovery.fetch_add(1, Ordering::AcqRel);
                        let publications = media_room.local_participant().track_publications();
                        let published = |name| {
                            publications
                                .values()
                                .any(|publication| publication.name() == name)
                        };
                        if !published(TRACK_NAME)
                            || (audio_expected.load(Ordering::Acquire)
                                && !published(AUDIO_TRACK_NAME))
                        {
                            cancellation.screen.cancel();
                        }
                        if !published(CAMERA_TRACK_NAME) {
                            cancellation.camera.cancel();
                        }
                        update(&snapshot, |state| state.connection = "connected");
                    }
                    _ => {}
                }
            }
        });
        let (publish_policy, policy) = watch::channel(stream_policy);
        let policy_admission = admission.clone();
        let policy_updates = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(next) = policy_admission.stream_policy().await {
                    publish_policy.send_if_modified(|current| {
                        if current == &next {
                            return false;
                        }
                        *current = next;
                        true
                    });
                }
            }
        });
        Ok(Some(Self {
            admission: pending_admission.0.take().expect("Accepted room admission"),
            room,
            cloudflare_turn,
            events,
            policy,
            policy_updates,
            ended_video,
            expected_audio,
        }))
    }

    fn start_connection_test(&self) -> Option<ConnectionProbe> {
        // The HTTP speed test goes straight to the VPS. The relayed connection
        // relies on the normal default capacity and live receiver feedback.
        if self.cloudflare_turn {
            return None;
        }
        let admission = self.admission.clone();
        Some(ConnectionProbe(tokio::spawn(async move {
            admission.measure_connection().await
        })))
    }

    async fn close(self) {
        self.policy_updates.abort();
        let _ = self.room.close().await;
        self.events.abort();
        let _ = self.events.await;
        self.admission.leave().await;
    }
}

struct ConnectionProbe(JoinHandle<crate::network::Capacity>);
impl ConnectionProbe {
    fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
    fn abort(&self) {
        self.0.abort();
    }
    async fn finish(mut self) -> Result<crate::network::Capacity, tokio::task::JoinError> {
        (&mut self.0).await
    }
}
impl Drop for ConnectionProbe {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Streams {
    screen: Option<Stream>,
    camera: Option<Stream>,
}

impl Streams {
    fn slot(&mut self, kind: Kind) -> &mut Option<Stream> {
        match kind {
            Kind::Screen => &mut self.screen,
            Kind::Camera => &mut self.camera,
        }
    }

    fn publish_snapshot(&self, state: &mut Snapshot) {
        state.sharing = self.screen.is_some();
        state.camera_sharing = self.camera.is_some();
        state.camera_mode = self.camera.as_ref().map(|stream| stream.mode);
        state.camera_feed = self
            .camera
            .as_ref()
            .and_then(|stream| stream.camera_feed.clone());
        if !state.sharing {
            state.active_selection = None;
        }
        let primary = self.screen.as_ref().or(self.camera.as_ref());
        state.self_preview = primary
            .map(|stream| stream.previews.clone())
            .unwrap_or_default();
        state.mode = primary.map(|stream| stream.mode);
        state.metrics = primary
            .and_then(|s| s.metrics.lock().ok().map(|value| value.clone()))
            .unwrap_or_default();
        state.audio = primary
            .and_then(|s| s.audio_metrics.lock().ok().map(|value| value.clone()))
            .unwrap_or_default();
        state.delivery = primary
            .and_then(|s| s.delivery.lock().ok().map(|value| value.clone()))
            .unwrap_or_default();
    }

    async fn stop_all(&mut self, room: &Room) {
        for stream in [self.screen.take(), self.camera.take()]
            .into_iter()
            .flatten()
        {
            let _ = stream.stop(room).await;
        }
    }

    fn upload_cap(
        &self,
        capacity: &crate::network::Capacity,
        kind: Kind,
        target: u64,
    ) -> Option<u64> {
        let other = match kind {
            Kind::Screen => self.camera.as_ref(),
            Kind::Camera => self.screen.as_ref(),
        };
        let cap = capacity.upload_video_cap()?;
        Some(other.map_or(cap, |other| cap * target / (target + other.mode.bitrate)))
    }

    async fn maintain(
        &mut self,
        joined: &Session,
        cancellation: &CaptureStops,
        capacity: &crate::network::Capacity,
        policy: &StreamPolicy,
    ) -> (&'static str, Result<()>) {
        let screen_cap = self
            .screen
            .as_ref()
            .and_then(|stream| self.upload_cap(capacity, Kind::Screen, stream.mode.bitrate));
        let camera_cap = self
            .camera
            .as_ref()
            .and_then(|stream| self.upload_cap(capacity, Kind::Camera, stream.mode.bitrate));
        // The SFU's policy grace period starts for both publications at once.
        // A slow unpublish or encoder start must not delay the other track.
        let (screen, camera) = tokio::join!(
            Self::maintain_slot(
                &mut self.screen,
                joined,
                &cancellation.screen,
                screen_cap,
                policy
            ),
            Self::maintain_slot(
                &mut self.camera,
                joined,
                &cancellation.camera,
                camera_cap,
                policy
            ),
        );
        let notice = [screen.as_ref(), camera.as_ref()]
            .into_iter()
            .filter_map(|result| result.ok().copied())
            .find(|notice| !notice.is_empty())
            .unwrap_or_default();
        (notice, screen.and(camera).map(|_| ()))
    }

    async fn maintain_slot(
        slot: &mut Option<Stream>,
        joined: &Session,
        cancellation: &CaptureCancellation,
        cap: Option<u64>,
        policy: &StreamPolicy,
    ) -> Result<&'static str> {
        let Some(active) = slot.as_ref() else {
            return Ok("");
        };
        active.rate.set_upload_cap(cap);
        if active.finished() {
            let active = slot.take().expect("finished stream");
            active.stop(&joined.room).await?;
            return Ok("");
        }
        // A concurrent Stop must see either the active token or this replacement.
        let replacement = cancellation.register();
        if joined.room.connection_state() != ConnectionState::Connected || active.cancelled() {
            return Ok("");
        }
        if active.policy() != policy {
            let active = slot.take().expect("stream with outdated policy");
            let (active, notice) = active
                .update_policy(&joined.room, joined.admission.clone(), replacement, policy.clone())
                .await
                .context("Sharing stopped because the stream could not meet the server’s updated limits.")?;
            *slot = Some(active);
            return Ok(notice);
        }
        match active.compatible_config(&joined.room) {
            Ok(None) => {}
            Ok(Some(config)) => {
                let active = slot.take().expect("stream to replace");
                *slot = Some(
                    active
                        .fallback(&joined.room, joined.admission.clone(), replacement, config)
                        .await?,
                );
            }
            Err(error) => {
                let active = slot.take().expect("incompatible stream");
                let _ = active.stop(&joined.room).await;
                return Err(error);
            }
        }
        Ok("")
    }

    async fn end_publications(&mut self, session: &mut Session) -> bool {
        let mut ended = false;
        while let Ok(sid) = session.ended_video.try_recv() {
            for kind in Kind::ALL {
                let slot = self.slot(kind);
                if slot.as_ref().is_some_and(|stream| stream.sid() == sid)
                    && let Some(stream) = slot.take()
                {
                    let _ = stream.stop_ended_publication(&session.room).await;
                    ended = true;
                }
            }
        }
        ended
    }
}

const DISCOVERY_UNAVAILABLE_ERROR: &str =
    "Capture source discovery is temporarily unavailable. Retrying…";

struct DiscoveryOutput {
    sources: sources::Discovery,
    encoders: Vec<Encoder>,
}

fn run_discovery_with<D, E>(cancel: &AtomicBool, discover: D, encoders: E) -> DiscoveryOutput
where
    D: FnOnce(&AtomicBool) -> sources::Discovery,
    E: FnOnce() -> Vec<Encoder>,
{
    let sources = discover(cancel);
    let encoders = if cancel.load(Ordering::Acquire) {
        Vec::new()
    } else {
        encoders()
    };
    DiscoveryOutput { sources, encoders }
}

// Never hold an available video catalog behind WASAPI or ScreenCaptureKit audio.
#[derive(Default)]
struct AudioDiscovery {
    job: Option<JoinHandle<Result<Vec<audio::Application>>>>,
    requested: bool,
    retry_at: Option<Instant>,
    failures: u32,
}

impl AudioDiscovery {
    fn tick(&mut self, shutdown: &Arc<Shutdown>, now: Instant) {
        if !self.requested
            || shutdown.requested.load(Ordering::Acquire)
            || self.job.is_some()
            || self.retry_at.is_some_and(|at| now < at)
        {
            return;
        }
        self.requested = false;
        self.retry_at = None;
        let shutdown = shutdown.clone();
        self.job = Some(tokio::task::spawn_blocking(move || {
            let cancelled = || shutdown.requested.load(Ordering::Acquire);
            audio::applications_cancellable(Some(&cancelled))
        }));
    }

    fn complete(
        &mut self,
        result: Result<Vec<audio::Application>>,
        snapshot: &Arc<Mutex<Snapshot>>,
        now: Instant,
    ) {
        const ERROR: &str = "Audio application discovery is unavailable. Video remains available.";
        match result {
            Ok(apps) => {
                self.failures = 0;
                update(snapshot, |state| {
                    state.applications = apps;
                    if state.error == ERROR {
                        state.error.clear();
                    }
                });
            }
            Err(_) => {
                self.requested = true;
                self.retry_at = Some(now + Duration::from_secs((1 << self.failures).min(10)));
                self.failures = (self.failures + 1).min(4);
                update(snapshot, |state| {
                    if state.error.is_empty() {
                        state.error = ERROR.into();
                    }
                });
            }
        }
    }
}

struct SourceDiscovery {
    job: Option<JoinHandle<DiscoveryOutput>>,
    queued: bool,
    retry_at: Option<Instant>,
    unavailable_backoff: Duration,
    audio: AudioDiscovery,
}

impl SourceDiscovery {
    fn new() -> Self {
        Self {
            job: None,
            queued: false,
            retry_at: None,
            unavailable_backoff: Duration::from_secs(1),
            audio: AudioDiscovery::default(),
        }
    }

    fn request(&mut self, shutdown: &Arc<Shutdown>, now: Instant) {
        if shutdown.requested.load(Ordering::Acquire) {
            return;
        }
        if self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        if self.job.is_some() {
            self.queued = true;
            return;
        }
        self.spawn(shutdown);
    }

    fn spawn(&mut self, shutdown: &Arc<Shutdown>) {
        self.queued = false;
        self.retry_at = None;
        let shutdown = shutdown.clone();
        self.job = Some(tokio::task::spawn_blocking(move || {
            run_discovery_with(
                &shutdown.requested,
                |cancel| {
                    let cancelled = || cancel.load(Ordering::Acquire);
                    sources::discover_cancellable(Some(&cancelled))
                },
                crate::encoding::encoders,
            )
        }));
    }

    fn apply(
        &mut self,
        output: DiscoveryOutput,
        snapshot: &Arc<Mutex<Snapshot>>,
        shutdown: &Arc<Shutdown>,
        now: Instant,
    ) {
        if shutdown.requested.load(Ordering::Acquire) {
            self.queued = false;
            self.retry_at = None;
            return;
        }
        match output.sources {
            sources::Discovery::Cancelled => {}

            sources::Discovery::Available(list) => {
                self.audio.requested = !cfg!(target_os = "macos") || !list.is_empty();
                self.unavailable_backoff = Duration::from_secs(1);
                self.retry_at = None;
                update(snapshot, |state| {
                    state.sources = list.into_iter().map(|source| source.info).collect();
                    state.encoders = output.encoders;
                    state.screen_recording_warning = false;
                    if state.error == DISCOVERY_UNAVAILABLE_ERROR {
                        state.error.clear();
                    }
                });
            }
            sources::Discovery::PermissionDenied => {
                self.audio = AudioDiscovery::default();
                self.unavailable_backoff = Duration::from_secs(1);
                // Wait for a user action or return from Settings, even when
                // the helper and the GUI disagree about authorization.
                self.retry_at = None;
                self.queued = false;
                update(snapshot, |state| {
                    state.sources.clear();
                    state.applications.clear();
                    state.encoders = output.encoders;
                    state.screen_recording_warning = true;
                    if state.error == DISCOVERY_UNAVAILABLE_ERROR {
                        state.error.clear();
                    }
                });
            }
            sources::Discovery::Unavailable => {
                let delay = self.unavailable_backoff;
                self.unavailable_backoff = (delay * 2).min(Duration::from_secs(10));
                self.retry_at = Some(now + delay);
                update(snapshot, |state| {
                    state.encoders = output.encoders;
                    state.screen_recording_warning = false;
                    if state.error.is_empty() {
                        state.error = DISCOVERY_UNAVAILABLE_ERROR.into();
                    }
                });
            }
        }
    }

    fn tick(&mut self, shutdown: &Arc<Shutdown>, now: Instant) {
        self.audio.tick(shutdown, now);
        if self.job.is_none() && !shutdown.requested.load(Ordering::Acquire) {
            if let Some(at) = self.retry_at {
                if now >= at {
                    self.spawn(shutdown);
                }
            } else if self.queued {
                self.spawn(shutdown);
            }
        }
    }
}

// Permission recovery and audio retries must progress even when joining a
// room or stopping a publication is awaiting network I/O.
async fn discovery_loop(
    mut source_discovery: SourceDiscovery,
    mut requests: mpsc::Receiver<()>,
    snapshot: Arc<Mutex<Snapshot>>,
    shutdown: Arc<Shutdown>,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            biased;
            _ = shutdown.wait() => break,
            finished = async {
                match &mut source_discovery.job {
                    Some(job) => job.await,
                    None => std::future::pending().await,
                }
            } => {
                source_discovery.job = None;
                if let Ok(output) = finished {
                    source_discovery.apply(output, &snapshot, &shutdown, Instant::now());
                }
                source_discovery.tick(&shutdown, Instant::now());
                continue;
            }
            finished = async {
                match &mut source_discovery.audio.job {
                    Some(job) => job.await,
                    None => std::future::pending().await,
                }
            } => {
                source_discovery.audio.job = None;
                if !shutdown.requested.load(Ordering::Acquire) {
                    source_discovery.audio.complete(finished.context("Audio discovery stopped.").and_then(|value| value), &snapshot, Instant::now());
                }
                continue;
            }
            request = requests.recv() => {
                if request.is_none() { break; }
                source_discovery.request(&shutdown, Instant::now());
            }
            _ = tick.tick() => source_discovery.tick(&shutdown, Instant::now()),
        }
    }
}

async fn worker(
    mut commands: mpsc::Receiver<QueuedCommand>,
    snapshot: Arc<Mutex<Snapshot>>,
    cancellation: Cancellation,
    shutdown: Arc<Shutdown>,
    local_media_only: bool,
) {
    // Finish Media Foundation plugin initialization before opening any native
    // encoder sessions. Camera discovery runs when sharing or refreshing cameras.
    #[cfg(windows)]
    let _ = gstreamer::Plugin::load_by_name("mediafoundation");
    let encoders = crate::encoding::encoders();
    update(&snapshot, |state| {
        state.encoders = encoders.clone();
    });
    let (refresh, requests) = mpsc::channel(1);
    let mut discovery = SourceDiscovery::new();
    discovery.request(&shutdown, Instant::now());
    tokio::spawn(discovery_loop(
        discovery,
        requests,
        snapshot.clone(),
        shutdown.clone(),
    ));
    let mut cameras: Vec<camera::Device> = Vec::new();
    let mut camera_discovery: Option<JoinHandle<Result<Vec<camera::Device>>>> = None;
    let publish_cameras = |result: Result<Vec<camera::Device>>| {
        update(&snapshot, |state| {
            match &result {
                Ok(cameras) => {
                    state.cameras = cameras.iter().map(|device| device.info.clone()).collect();
                    state.camera_error.clear();
                }
                Err(error) => {
                    state.cameras.clear();
                    state.camera_error = error.to_string();
                }
            }
            state.refreshing_cameras = false;
            state.cameras_ready = true;
        });
        result
    };
    let mut session: Option<Session> = None;
    let mut streams = Streams::default();
    let mut playback = crate::playback::Playback::new();
    let mut download_budget = None;
    let mut probe: Option<ConnectionProbe> = None;
    let mut capacity = crate::network::Capacity::default();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        let queued = tokio::select! {
            biased;
            _ = shutdown.wait() => QueuedCommand { command: Command::Shutdown, capture: None, join: None },
            command = commands.recv() => command.unwrap_or(QueuedCommand { command: Command::Shutdown, capture: None, join: None }),
            _ = tick.tick() => {
                if camera_discovery.as_ref().is_some_and(JoinHandle::is_finished)
                    && let Some(job) = camera_discovery.take()
                {
                    cameras = publish_cameras(job.await.context("Camera discovery stopped.").and_then(|result| result)).unwrap_or_default();
                }
                if probe.as_ref().is_some_and(|job|job.is_finished()) && let Some(job)=probe.take() {
                        let mut result=job.finish().await.unwrap_or_else(|_|crate::network::Capacity{error:"Connection measurement unavailable. Try again in Advanced.".into(),..Default::default()});
                        result.download_bps=result.download_bps.or(capacity.download_bps);
                        result.upload_bps=result.upload_bps.or(capacity.upload_bps);
                        capacity=result;
                        if download_budget.is_none(){playback.set_budget(capacity.watching_allowance());}
                        update(&snapshot,|state|{state.capacity=capacity.clone();state.testing_connection=false;});
                }
                if let Some(joined) = &mut session {
                    if streams.end_publications(joined).await {
                        update(&snapshot, |state| {
                            state.policy_notice = "";
                            state.error = "Sharing stopped because the media server ended the video publication.".into();
                        });
                    }
                    let policy = joined.policy.borrow().clone();
                    update(&snapshot, |state| {
                        if state.stream_policy != policy {
                            state.stream_policy = policy.clone();
                            state.policy_notice = "";
                        }
                    });
                    let mut ids:Vec<_>=joined.room.remote_participants().values().map(|p|{
                        let name=p.name();(p.identity().to_string(),if name.is_empty(){"Participant".to_owned()}else{name})
                    }).collect();
                    ids.sort_by_key(|(id,name)|(name.to_lowercase(),id.clone()));
                    update(&snapshot,|state|{state.participants=ids.iter().map(|(_,name)|name.clone()).collect();state.participant_ids=ids;});
                    if joined.room.connection_state() == ConnectionState::Connected {
                        match playback.reconcile(&joined.room, &joined.admission).await {
                            Ok(tiles) => update(&snapshot, |state| state.tiles = tiles),
                            Err(_) => update(&snapshot, |state| state.error = "Could not update native playback. Rejoin the room.".into()),
                        }
                    } else {
                        if joined.room.connection_state() == ConnectionState::Reconnecting { playback.suspend(); }
                        else { playback = crate::playback::Playback::new(); }
                        update(&snapshot, |state| state.tiles.clear());
                    }
                    let (notice, result) = streams.maintain(joined, &cancellation, &capacity, &policy).await;
                    update(&snapshot, |state| {
                        streams.publish_snapshot(state);
                        if !notice.is_empty() { state.policy_notice = notice; }
                        if let Err(error) = result { state.error = error.to_string(); }
                    });
                }
                continue;
            }
        };
        let command = queued.command;
        if matches!(command, Command::RefreshSources) {
            let _ = refresh.try_send(());
            continue;
        }
        if let Command::RefreshCameras { preview_release } = command {
            if camera::available() && camera_discovery.is_none() && streams.camera.is_none() {
                camera_discovery = Some(tokio::spawn(async move {
                    if let Some(release) = preview_release {
                        tokio::task::spawn_blocking(move || release.wait(&AtomicBool::new(false)))
                            .await
                            .context("Camera preview worker stopped.")??;
                    }
                    camera::discover().await
                }));
            } else if camera_discovery.is_none() {
                update(&snapshot, |state| state.refreshing_cameras = false);
            }
            continue;
        }
        let shutdown = matches!(command, Command::Shutdown);
        let completes_screen = matches!(
            command,
            Command::Start { .. } | Command::Apply { .. } | Command::Stop
        );
        let completes_camera = matches!(command, Command::StartCamera { .. } | Command::StopCamera);
        let ends_session = matches!(
            command,
            Command::Join { .. } | Command::Leave | Command::Shutdown
        );
        let result: Result<()> = async {
            match command {
                Command::Join {
                    invitation,
                    name,
                    route,
                    account,
                    voice,
                } => {
                    if let Some(job) = probe.take() {
                        job.abort();
                    }
                    capacity = crate::network::Capacity::default();
                    update(&snapshot, |state| {
                        state.capacity = capacity.clone();
                        state.can_test_connection = false;
                        state.testing_connection = false;
                    });
                    playback = crate::playback::Playback::new();
                    playback.set_budget(download_budget);
                    if let Some(joined) = session.as_ref() {
                        streams.stop_all(&joined.room).await;
                    }
                    if let Some(joined) = session.take() {
                        joined.close().await;
                    }
                    update(&snapshot, |state| {
                        state.connection = "connecting";
                        state.sharing = false;
                        state.camera_sharing = false;
                        state.self_preview = Arc::default();
                        state.room_name.clear();
                        state.participants.clear();
                    });
                    let joined = Session::join(
                        &invitation,
                        (&name, account, voice),
                        JoinRoute {
                            transport: route,
                            local_media_only,
                        },
                        snapshot.clone(),
                        cancellation.clone(),
                        playback.recovery_signal(),
                        queued.join.context("Room join was cancelled.")?,
                    )
                    .await?;
                    if let Some(joined) = joined {
                        probe = joined.start_connection_test();
                        update(&snapshot, |state| {
                            state.connection = "connected";
                            state.profile_access = Some(joined.admission.clone());
                            state.stream_policy = joined.policy.borrow().clone();
                            state.policy_notice = "";
                            state.room_name = joined.admission.room_name.clone();
                            state.can_test_connection = !joined.cloudflare_turn;
                            state.testing_connection = probe.is_some();
                        });
                        session = Some(joined);
                    } else {
                        update(&snapshot, |state| state.connection = "disconnected");
                    }
                }
                command @ (Command::Start { .. }
                | Command::Apply { .. }
                | Command::StartCamera { .. }) => {
                    let joined = session.as_ref().context("Join a room first.")?;
                    let stop = queued.capture.context("Capture request was cancelled.")?;
                    anyhow::ensure!(
                        !stop.load(Ordering::Acquire),
                        "Capture request was cancelled."
                    );
                    let encoders = crate::encoding::encoders();
                    let policy = joined.policy.borrow().clone();
                    let (mut config, selection) = match command {
                        Command::StartCamera {
                            device_id,
                            quality,
                            preferred_codec,
                            preview_release,
                        } => {
                            anyhow::ensure!(
                                streams.camera.is_none(),
                                "Your camera is already sharing."
                            );
                            if let Some(release) = preview_release {
                                let cancelled = stop.clone();
                                tokio::task::spawn_blocking(move || release.wait(&cancelled))
                                    .await
                                    .context("Camera preview worker stopped.")??;
                            }
                            let encoder = encoders
                                .iter()
                                .find(|encoder| {
                                    encoder.codec == preferred_codec.unwrap_or(Codec::H264)
                                })
                                .or_else(|| encoders.first())
                                .context("Choose an available hardware encoder.")?
                                .clone();
                            if cfg!(target_os = "macos")
                                || camera_discovery.is_some()
                                || device_id.is_empty()
                                || !cameras.iter().any(|device| device.info.id == device_id)
                            {
                                let mut job = camera_discovery
                                    .take()
                                    .unwrap_or_else(|| tokio::spawn(camera::discover()));
                                let cancelled = async {
                                    while !stop.load(Ordering::Acquire) {
                                        tokio::time::sleep(Duration::from_millis(25)).await;
                                    }
                                };
                                let result = tokio::select! {
                                    biased;
                                    _ = cancelled => {
                                        job.abort();
                                        update(&snapshot, |state| state.refreshing_cameras = false);
                                        anyhow::bail!("Capture request was cancelled.");
                                    }
                                    result = &mut job => result.context("Camera discovery stopped.").and_then(|result| result),
                                };
                                cameras = publish_cameras(result)?;
                            }
                            anyhow::ensure!(
                                !stop.load(Ordering::Acquire),
                                "Capture request was cancelled."
                            );
                            let device = if device_id.is_empty() {
                                cameras.first().context(camera::NO_CAMERA)?
                            } else {
                                cameras
                                    .iter()
                                    .find(|device| device.info.id == device_id)
                                    .context("Refresh cameras and select an available device.")?
                            };
                            let source = device.source(quality)?;
                            (
                                StreamConfig {
                                    source,
                                    encoder,
                                    quality,
                                    policy,
                                    audio: audio::Choice::Off,
                                    exclusions: Vec::new(),
                                },
                                None,
                            )
                        }
                        Command::Start {
                            source_id,
                            encoder,
                            quality,
                            exclusions,
                            audio: _requested_audio,
                        }
                        | Command::Apply {
                            source_id,
                            encoder,
                            quality,
                            exclusions,
                            audio: _requested_audio,
                        } => {
                            let source = sources::enumerate()
                                .into_iter()
                                .find(|source| source.info.id == source_id)
                                .context("Refresh and choose a capture source.")?;
                            let selection = SharingSelection {
                                source_id,
                                encoder: encoder.clone(),
                                quality,
                            };
                            let encoder = encoders
                                .iter()
                                .find(|candidate| candidate.factory == encoder)
                                .context("Choose an available hardware encoder.")?
                                .clone();
                            let audio = audio::for_source(&source, &exclusions)?;
                            (
                                StreamConfig {
                                    source,
                                    encoder,
                                    quality,
                                    policy,
                                    audio,
                                    exclusions,
                                },
                                Some(selection),
                            )
                        }
                        _ => unreachable!("Only capture commands are handled here"),
                    };
                    let preferred_encoder = config.encoder.clone();
                    config.negotiate(&joined.room, &preferred_encoder, &encoders)?;
                    let mode = config.mode()?;
                    let kind = config.kind();
                    let cap = streams.upload_cap(&capacity, kind, mode.bitrate);
                    let slot = streams.slot(kind);
                    if let Some(active) = slot.as_mut()
                        && active.apply_live(&config)?
                    {
                        active.preferred_encoder = preferred_encoder;
                        update(&snapshot, |state| state.active_selection = selection);
                        return Ok(());
                    }
                    if let Some(active) = slot.take() {
                        active.stop(&joined.room).await?;
                    }
                    if kind == Kind::Screen {
                        joined
                            .expected_audio
                            .store(config.audio != audio::Choice::Off, Ordering::Release);
                    }
                    let mut active =
                        Stream::start_with_upload_cap(&joined.room, config, stop.clone(), cap)
                            .await?;
                    active.preferred_encoder = preferred_encoder;
                    if stop.load(Ordering::Acquire) {
                        let _ = active.stop(&joined.room).await;
                    } else {
                        active.start_previews(joined.admission.clone());
                        *slot = Some(active);
                        if kind == Kind::Screen {
                            update(&snapshot, |state| state.active_selection = selection);
                        }
                    }
                }
                command @ (Command::Stop | Command::StopCamera) => {
                    let kind = if matches!(command, Command::StopCamera) {
                        Kind::Camera
                    } else {
                        Kind::Screen
                    };
                    if let (Some(active), Some(joined)) =
                        (streams.slot(kind).take(), session.as_ref())
                    {
                        active.stop(&joined.room).await?;
                    }
                }
                Command::Leave | Command::Shutdown => {
                    if let Some(job) = probe.take() {
                        job.abort();
                    }
                    capacity = crate::network::Capacity::default();
                    update(&snapshot, |state| {
                        state.capacity = capacity.clone();
                        state.can_test_connection = false;
                        state.testing_connection = false;
                    });
                    if let Some(joined) = session.as_ref() {
                        streams.stop_all(&joined.room).await;
                    }
                    if let Some(joined) = session.take() {
                        joined.close().await;
                    }
                    playback = crate::playback::Playback::new();
                    playback.set_budget(download_budget);
                    update(&snapshot, |state| {
                        state.connection = "disconnected";
                        state.stream_policy = StreamPolicy::default();
                        state.policy_notice = "";
                        state.sharing = false;
                        state.self_preview = Arc::default();
                        state.room_name.clear();
                        state.tiles.clear();
                        state.participants.clear();
                    });
                }
                Command::RefreshSources => {
                    unreachable!("Source refresh is handled before room operations")
                }
                Command::RefreshCameras { .. } => {
                    unreachable!("Camera discovery is handled before room operations")
                }
                Command::DownloadBudget { bps } => {
                    anyhow::ensure!(
                        bps.is_none_or(
                            |bps| (1_000_000..=crate::network::PROBE_CAP_BPS).contains(&bps)
                        ),
                        "Choose a watching budget from 1 to 200 Mbps."
                    );
                    download_budget = bps;
                    playback.set_budget(bps.or_else(|| capacity.watching_allowance()));
                }
                Command::MeasureConnection => {
                    let joined = session.as_ref().context("Join a room first.")?;
                    probe = joined.start_connection_test();
                    update(&snapshot, |state| {
                        state.testing_connection = probe.is_some()
                    });
                }
                Command::Watch { id, kind, enabled } => {
                    session.as_ref().context("Join a room first.")?;
                    playback.watch(id, kind, enabled)?;
                }
            }
            Ok(())
        }
        .await;
        update(&snapshot, |state| {
            state.busy = false;
            state.operation = "";
            if completes_screen || ends_session {
                state.capture_pending = false;
            }
            if completes_camera || ends_session {
                state.camera_pending = false;
            }
            streams.publish_snapshot(state);
            if let Err(error) = result {
                state.error = error.to_string();
                if state.connection == "connecting" {
                    state.connection = "disconnected";
                }
            }
        });
        if shutdown {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn permission_recovery_publishes_while_room_join_is_pending() {
        let shutdown = Arc::new(Shutdown::default());
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        update(&snapshot, |state| {
            state.connection = "connecting";
            state.screen_recording_warning = true;
        });
        let (_refresh, requests) = mpsc::channel(1);
        let mut discovery = SourceDiscovery::new();
        discovery.job = Some(tokio::spawn(async {
            DiscoveryOutput {
                sources: sources::Discovery::Available(vec![sources::fixture()]),
                encoders: Vec::new(),
            }
        }));
        // Keep this test independent of physical audio endpoint enumeration.
        discovery.audio.job = Some(tokio::spawn(std::future::pending()));
        let task = tokio::spawn(discovery_loop(
            discovery,
            requests,
            snapshot.clone(),
            shutdown.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while snapshot.lock().unwrap().screen_recording_warning {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        shutdown.request();
        task.await.unwrap();
        let state = snapshot.lock().unwrap();
        assert_eq!(state.connection, "connecting");
        assert_eq!(state.sources.len(), 1);
    }

    #[test]
    fn room_switch_cancels_capture_before_the_worker_handles_the_join() {
        let (sender, mut receiver) = mpsc::channel(8);
        let controller = Controller {
            commands: sender,
            snapshot: Arc::default(),
            cancellation: Arc::default(),
            join_cancellation: JoinCancellation::new(),
            shutdown: Arc::default(),
            worker: None,
        };
        let capture = controller.cancellation.screen.register();
        let camera = controller.cancellation.camera.register();
        controller.send(Command::Join {
            invitation: String::new(),
            name: "Friend".into(),
            route: connection::Route::Auto,
            account: None,
            voice: None,
        });
        assert!(capture.load(Ordering::Acquire));
        assert!(camera.load(Ordering::Acquire));
        let queued = receiver.try_recv().unwrap();
        assert!(matches!(queued.command, Command::Join { .. }));
        assert!(queued.capture.is_none());
    }

    #[test]
    fn each_stop_cancels_only_its_source() {
        let (controller, _) = Controller::recording_for_test(Snapshot::default());
        let screen = controller.cancellation.screen.register();
        let camera = controller.cancellation.camera.register();
        controller.send(Command::StopCamera);
        assert!(camera.load(Ordering::Acquire));
        assert!(!screen.load(Ordering::Acquire));
        let next_camera = controller.cancellation.camera.register();
        controller.send(Command::Stop);
        assert!(screen.load(Ordering::Acquire));
        assert!(!next_camera.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn shutdown_bypasses_a_full_queue_and_rejects_new_work() {
        gstreamer::init().unwrap();
        let (sender, receiver) = mpsc::channel(8);
        let controller = Controller {
            commands: sender,
            snapshot: Arc::default(),
            cancellation: Arc::default(),
            join_cancellation: JoinCancellation::new(),
            shutdown: Arc::default(),
            worker: None,
        };
        for _ in 0..8 {
            controller.send(Command::DownloadBudget { bps: Some(0) });
        }
        assert_eq!(controller.commands.capacity(), 0);
        let capture = controller.cancellation.screen.register();
        controller.begin_shutdown();
        controller.begin_shutdown();
        assert!(capture.load(Ordering::Acquire));
        assert!(!controller.shutdown_finished());
        controller.send(Command::DownloadBudget { bps: Some(0) });
        let completion = WorkerCompletion(controller.shutdown.clone());
        tokio::time::timeout(
            Duration::from_secs(10),
            worker(
                receiver,
                controller.snapshot.clone(),
                controller.cancellation.clone(),
                controller.shutdown.clone(),
                false,
            ),
        )
        .await
        .expect("Shutdown must bypass queued actions");
        drop(completion);
        assert!(controller.shutdown_finished());
        assert!(
            !controller
                .snapshot()
                .error
                .contains("Choose a watching budget")
        );
        assert!(!controller.snapshot().sharing);
        assert_eq!(controller.snapshot().connection, "disconnected");
    }

    #[test]
    fn source_catalog_refresh_is_quiet_and_has_no_capture_authority() {
        let (sender, mut receiver) = mpsc::channel(8);
        let snapshot = Arc::new(Mutex::new(Snapshot {
            busy: true,
            operation: "Applying stream settings…",
            error: "Preserve operation feedback".into(),
            capture_pending: true,
            sharing: true,
            ..Default::default()
        }));
        let controller = Controller {
            commands: sender,
            snapshot: snapshot.clone(),
            cancellation: Arc::default(),
            join_cancellation: JoinCancellation::new(),
            shutdown: Arc::default(),
            worker: None,
        };
        controller.send(Command::RefreshSources);
        let command = receiver.try_recv().expect("Quiet source update");
        assert!(matches!(command.command, Command::RefreshSources));
        assert!(command.capture.is_none());
        assert!(command.join.is_none());
        let state = snapshot.lock().unwrap();
        assert!(state.busy && state.sharing && state.capture_pending);
        assert_eq!(state.operation, "Applying stream settings…");
        assert_eq!(state.error, "Preserve operation feedback");
    }

    #[tokio::test]
    async fn cancelling_join_returns_promptly_and_releases_late_results() -> Result<()> {
        let cancellation = JoinCancellation::new();
        let ticket = cancellation.ticket();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, finish) = tokio::sync::oneshot::channel();
        let (cleaned, cleanup) = tokio::sync::oneshot::channel();
        let pending = tokio::spawn(async move {
            ticket
                .run(
                    async move {
                        let _ = started.send(());
                        finish.await.context("Release join fixture")?;
                        Ok(17_u64)
                    },
                    |value| async move {
                        let _ = cleaned.send(value);
                    },
                )
                .await
        });
        ready.await?;
        cancellation.cancel();
        let result = tokio::time::timeout(Duration::from_secs(1), pending).await?;
        assert!(result??.is_none());
        assert_eq!(
            cancellation
                .ticket()
                .run(async { Ok(31_u64) }, |_| async {})
                .await?,
            Some(31)
        );
        let _ = release.send(());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), cleanup).await??,
            17
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_join_cancelled_before_processing_never_starts_network_work() -> Result<()> {
        let cancellation = JoinCancellation::new();
        let ticket = cancellation.ticket();
        cancellation.cancel();
        let ran = Arc::new(AtomicBool::new(false));
        let observed = ran.clone();
        assert!(
            ticket
                .run(
                    async move {
                        ran.store(true, Ordering::Release);
                        Ok(())
                    },
                    |_| async {}
                )
                .await?
                .is_none()
        );
        assert!(!observed.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn bitrate_edit_keeps_active_geometry_after_source_aspect_changes_and_rejects_invalid_edits() {
        let current = StreamConfig {
            source: sources::fixture(),
            encoder: Encoder {
                factory: "fixture".into(),
                label: "Synthetic".into(),
                codec: Codec::H265,
            },
            quality: Settings::default(),
            policy: StreamPolicy::default(),
            audio: audio::Choice::Off,
            exclusions: Vec::new(),
        };
        let mode = Mode {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate: 12_000_000,
        };
        let mut next = current.clone();
        next.source.info.width = 2560;
        next.quality.bitrate = crate::quality::Bitrate::Manual(25_000_000);
        assert_eq!(
            next.live_mode(&current, mode).unwrap(),
            Some(Mode {
                bitrate: 25_000_000,
                ..mode
            })
        );
        next.quality.fps = 120;
        assert_eq!(next.live_mode(&current, mode).unwrap(), None);
        next.quality.fps = 60;
        next.quality.bitrate = crate::quality::Bitrate::Manual(0);
        assert!(next.live_mode(&current, mode).is_err());
        next.quality.bitrate = crate::quality::Bitrate::Auto;
        next.source.info.width = 1280;
        assert!(next.live_mode(&current, mode).is_err());
    }

    #[test]
    fn stop_reaches_active_and_queued_captures_without_cancelling_future_requests() {
        let cancellation = CaptureCancellation::default();
        let active = cancellation.register();
        let queued = cancellation.register();
        cancellation.cancel();
        assert!(active.load(Ordering::Acquire));
        assert!(queued.load(Ordering::Acquire));
        let later = cancellation.register();
        assert!(!later.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn cancelling_a_pending_operation_drops_its_capture_lease() {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let (started, entered) = tokio::sync::oneshot::channel();
        let operation = tokio::spawn(async move {
            let _lease = StopOnDrop::new(flag);
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        entered.await.unwrap();
        operation.abort();
        let _ = operation.await;
        assert!(stop.load(Ordering::Acquire));
    }

    #[test]
    fn capture_lease_disables_the_real_rtc_tracks_even_when_other_owners_retain_them() {
        let audio = LocalAudioTrack::create_audio_track(
            "lease audio",
            RtcAudioSource::Native(NativeAudioSource::new(
                AudioSourceOptions::default(),
                48000,
                2,
                0,
            )),
        );
        let video = LocalVideoTrack::create_video_track(
            "lease video",
            RtcVideoSource::Native(NativeVideoSource::new_encoded(VideoResolution {
                width: 1280,
                height: 720,
            })),
        );
        assert!(audio.rtc_track().enabled());
        assert!(video.rtc_track().enabled());
        let mut lease = StopOnDrop::new(Arc::new(AtomicBool::new(false)));
        lease.tracks = vec![
            LocalTrack::Audio(audio.clone()),
            LocalTrack::Video(video.clone()),
        ];
        drop(lease);
        assert!(!audio.rtc_track().enabled());
        assert!(!video.rtc_track().enabled());
    }

    #[tokio::test]
    async fn failed_sender_removal_closes_even_after_sdk_empties_its_publication_map() {
        let publications = Arc::new(Mutex::new(std::collections::HashSet::from([
            "audio", "video",
        ])));
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let closed = AtomicBool::new(false);
        let removals = ["audio", "video"].into_iter().map(|id| {
            let publications = publications.clone();
            let attempts = attempts.clone();
            async move {
                attempts.lock().unwrap().push(id);
                publications.lock().unwrap().remove(id);
                // SDK removes its map entry, then audio sender removal fails.
                id != "audio"
            }
        });
        settle_publications(
            removals,
            || !publications.lock().unwrap().is_empty(),
            async {
                closed.store(true, Ordering::Release);
            },
        )
        .await;
        assert!(publications.lock().unwrap().is_empty());
        assert_eq!(attempts.lock().unwrap().len(), 2);
        assert!(closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn successful_sender_removal_keeps_a_connected_media_identity_open() {
        let closed = AtomicBool::new(false);
        settle_publications(
            [std::future::ready(true), std::future::ready(true)],
            || false,
            async {
                closed.store(true, Ordering::Release);
            },
        )
        .await;
        assert!(!closed.load(Ordering::Acquire));
    }

    #[test]
    fn source_discovery_distinguishes_permission_denied_unavailable_and_recovery() {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let shutdown = Arc::new(Shutdown::default());
        let mut discovery = SourceDiscovery::new();
        let now = Instant::now();

        // Permission denial parks discovery, including a queued picker refresh.
        discovery.queued = true;
        discovery.apply(
            run_discovery_with(
                &shutdown.requested,
                |_| sources::Discovery::PermissionDenied,
                Vec::new,
            ),
            &snapshot,
            &shutdown,
            now,
        );
        {
            let state = snapshot.lock().unwrap();
            assert!(state.screen_recording_warning);
            assert!(state.error.is_empty());
        }
        assert!(discovery.retry_at.is_none());
        discovery.tick(&shutdown, now + Duration::from_secs(60));
        assert!(discovery.job.is_none());

        // Non-permission discovery failure does NOT show Screen Recording banner and backs off.
        discovery.apply(
            run_discovery_with(
                &shutdown.requested,
                |_| sources::Discovery::Unavailable,
                Vec::new,
            ),
            &snapshot,
            &shutdown,
            now + Duration::from_secs(1),
        );
        {
            let state = snapshot.lock().unwrap();
            assert!(!state.screen_recording_warning);
            assert_eq!(state.error, DISCOVERY_UNAVAILABLE_ERROR);
        }
        assert_eq!(discovery.retry_at, Some(now + Duration::from_secs(2)));
        assert_eq!(discovery.unavailable_backoff, Duration::from_secs(2));

        // Picker refresh requests before retry_at must respect backoff instead of respawning.
        discovery.request(&shutdown, now + Duration::from_millis(1500));
        assert!(discovery.job.is_none());
        assert!(!discovery.queued);
        discovery.tick(&shutdown, now + Duration::from_millis(1500));
        assert!(discovery.job.is_none());

        // Second consecutive unavailability doubles backoff.
        discovery.apply(
            run_discovery_with(
                &shutdown.requested,
                |_| sources::Discovery::Unavailable,
                Vec::new,
            ),
            &snapshot,
            &shutdown,
            now + Duration::from_secs(3),
        );
        assert_eq!(discovery.retry_at, Some(now + Duration::from_secs(5)));
        assert_eq!(discovery.unavailable_backoff, Duration::from_secs(4));

        // Successful discovery clears warning, transient error, and resets backoff.
        discovery.apply(
            run_discovery_with(
                &shutdown.requested,
                |_| sources::Discovery::Available(vec![sources::fixture()]),
                Vec::new,
            ),
            &snapshot,
            &shutdown,
            now + Duration::from_secs(6),
        );
        {
            let state = snapshot.lock().unwrap();
            assert!(!state.screen_recording_warning);
            assert!(state.error.is_empty());
            assert_eq!(state.sources.len(), 1);
            assert_eq!(state.sources[0].id, "fixture");
            assert!(state.applications.is_empty());
        }
        assert!(discovery.audio.requested);
        discovery
            .audio
            .complete(Err(anyhow::anyhow!("timeout")), &snapshot, now);
        assert_eq!(discovery.audio.retry_at, Some(now + Duration::from_secs(1)));
        assert!(!snapshot.lock().unwrap().screen_recording_warning);
        discovery.audio.complete(
            Ok(vec![audio::Application {
                id: "com.example.player".into(),
                label: "Player".into(),
            }]),
            &snapshot,
            now,
        );
        assert_eq!(
            snapshot.lock().unwrap().applications[0].id,
            "com.example.player"
        );
        assert_eq!(discovery.retry_at, None);
        assert_eq!(discovery.unavailable_backoff, Duration::from_secs(1));
    }

    #[tokio::test]
    async fn source_discovery_cancels_in_flight_job_and_discards_results_on_shutdown() {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let shutdown = Arc::new(Shutdown::default());
        let entered = Arc::new(AtomicBool::new(false));
        let entered_flag = entered.clone();
        let cancel_shutdown = shutdown.clone();
        let job = tokio::task::spawn_blocking(move || {
            run_discovery_with(
                &cancel_shutdown.requested,
                |cancel| {
                    entered_flag.store(true, Ordering::Release);
                    while !cancel.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    sources::Discovery::Available(vec![sources::fixture()])
                },
                Vec::new,
            )
        });
        let started = Instant::now();
        while !entered.load(Ordering::Acquire) {
            assert!(started.elapsed() < Duration::from_secs(1));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        shutdown.request();
        let output = tokio::time::timeout(Duration::from_secs(1), job)
            .await
            .expect("In-flight discovery must stop promptly on shutdown")
            .unwrap();
        let mut discovery = SourceDiscovery::new();
        discovery.queued = true;
        discovery.apply(output, &snapshot, &shutdown, Instant::now());
        assert!(snapshot.lock().unwrap().sources.is_empty());
        assert!(!discovery.queued);
        assert_eq!(discovery.retry_at, None);
    }
}
