//! Native room subscriptions. No capture, browser, or application authority in UI state.
use crate::quality::Codec;
use anyhow::{Context, Result};
use eframe::egui;
use futures_util::StreamExt;
use gstreamer::{self as gst, prelude::*};
use livekit::{
    prelude::*,
    webrtc::{
        MediaType,
        audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions},
        peer_connection_factory::PeerConnectionFactory,
        video_stream::native::{NativeVideoStream, NativeVideoStreamOptions},
    },
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::task::JoinHandle;

// Give late packets time to arrive on both tracks in the same WebRTC sync group.
const MINIMUM_PLAYOUT_DELAY: Duration = Duration::from_millis(75);

pub const LIMIT_PREFIX: &str = "podetelar.limit.";
pub const WATCH_PREFIX: &str = "podetelar.watch.";
use crate::codec_policy::{self, Codecs};
use crate::preview::Kind;
pub type Picture = Arc<Mutex<Option<Arc<egui::ColorImage>>>>;

#[derive(Default)]
pub struct Presentation {
    timing: Option<Arc<crate::av_qualification::Events>>,
    pub diagnostics: Arc<crate::stream_diagnostics::Panel>,
    pub overwritten: AtomicU64,
    pub viewport: Mutex<Option<(f32, f32)>>,
    pub width: AtomicU32,
    pub height: AtomicU32,
    requested: Mutex<Option<Instant>>,
    pub converted: AtomicU64,
    pub uploaded: AtomicU64,
    #[cfg(feature = "performance-experiments")]
    pub visible: AtomicBool,
    #[cfg(feature = "performance-experiments")]
    pub planar: Mutex<Option<Arc<crate::planar_experiment::Picture>>>,
    #[cfg(feature = "performance-experiments")]
    repaint: Mutex<Option<egui::Context>>,
}
impl Presentation {
    pub fn request(&self) {
        if let Ok(mut requested) = self.requested.lock() {
            *requested = Some(Instant::now());
        }
    }
    pub fn request_context(&self, ctx: &egui::Context) {
        self.request();
        #[cfg(feature = "performance-experiments")]
        if frame_driven_repaint()
            && let Ok(mut repaint) = self.repaint.lock()
        {
            *repaint = Some(ctx.clone());
        }
        #[cfg(not(feature = "performance-experiments"))]
        let _ = ctx;
    }
    fn active(&self) -> bool {
        self.requested.lock().is_ok_and(|requested| {
            requested.is_some_and(|time| time.elapsed() < Duration::from_millis(250))
        })
    }
    fn publish(&self, picture: &Picture, image: Arc<egui::ColorImage>) {
        if let Some(timing) = &self.timing {
            timing.video(&image);
        }
        self.converted.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut latest) = picture.lock() {
            if latest.is_some() {
                self.overwritten.fetch_add(1, Ordering::Relaxed);
            }
            *latest = Some(image);
        }
        #[cfg(feature = "performance-experiments")]
        if frame_driven_repaint()
            && let Ok(repaint) = self.repaint.lock()
            && let Some(ctx) = repaint.as_ref()
        {
            let elapsed = self
                .requested
                .lock()
                .ok()
                .and_then(|request| request.map(|time| time.elapsed()))
                .unwrap_or_default();
            ctx.request_repaint_after(Duration::from_millis(16).saturating_sub(elapsed));
        }
    }
}

#[cfg(feature = "performance-experiments")]
pub fn count_sdk_logs() -> Result<()> {
    struct Counter;
    impl log::Log for Counter {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            if record.target() == "libwebrtc" {
                SDK_MESSAGES.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn flush(&self) {}
    }
    static COUNTER: Counter = Counter;
    log::set_logger(&COUNTER)
        .map_err(|_| anyhow::anyhow!("Cannot enable local message counter."))?;
    log::set_max_level(log::LevelFilter::Debug);
    Ok(())
}
#[cfg(feature = "performance-experiments")]
pub static SDK_MESSAGES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "performance-experiments")]
pub static SUBSCRIPTION_SETTERS: AtomicU64 = AtomicU64::new(0);

fn apply_subscription(publication: &RemoteTrackPublication, enabled: bool) {
    if publication.is_desired() != enabled {
        #[cfg(feature = "performance-experiments")]
        SUBSCRIPTION_SETTERS.fetch_add(1, Ordering::Relaxed);
        publication.set_subscribed(enabled);
    }
}

#[cfg(feature = "performance-experiments")]
pub fn frame_driven_repaint() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var("PODETELAR_FRAME_REPAINT").is_ok_and(|value| value == "1"))
}
#[cfg(feature = "performance-experiments")]
fn conversion_jobs() -> Option<&'static Arc<tokio::sync::Semaphore>> {
    static JOBS: std::sync::OnceLock<Option<Arc<tokio::sync::Semaphore>>> =
        std::sync::OnceLock::new();
    JOBS.get_or_init(|| {
        std::env::var("PODETELAR_CONVERSION_WORKERS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|workers| (1..=4).contains(workers))
            .map(|workers| Arc::new(tokio::sync::Semaphore::new(workers)))
    })
    .as_ref()
}

#[derive(Clone)]
pub struct Tile {
    pub id: String,
    pub kind: Kind,
    pub name: String,
    pub codec: String,
    pub watching: bool,
    pub picture: Picture,
    pub presentation: Arc<Presentation>,
    pub frames: Arc<AtomicU64>,
    pub received_bps: Arc<AtomicU64>,
    pub volume: Arc<AtomicU32>,
    pub audio: Arc<Mutex<crate::audio::Metrics>>,
    pub status: String,
}

impl Tile {
    pub fn owner(&self) -> &str {
        match self.kind {
            Kind::Screen => &self.id,
            Kind::Camera => self.id.strip_suffix(".camera").unwrap_or(&self.id),
        }
    }
}

struct Watch {
    picture: Picture,
    presentation: Arc<Presentation>,
    frames: Arc<AtomicU64>,
    received_bps: Arc<AtomicU64>,
    volume: Arc<AtomicU32>,
    since: Instant,
    last_frame: Arc<Mutex<Instant>>,
    audio: Arc<Mutex<crate::audio::Metrics>>,
    error: Arc<Mutex<String>>,
    diagnostic_task: Option<Pump>,
    admitted: bool,
    video_sid: String,
}

impl Watch {
    fn new() -> Self {
        Self {
            picture: Arc::default(),
            presentation: Arc::default(),
            frames: Arc::default(),
            received_bps: Arc::default(),
            volume: Arc::new(AtomicU32::new(100)),
            since: Instant::now(),
            last_frame: Arc::new(Mutex::new(Instant::now())),
            audio: Arc::default(),
            error: Arc::default(),
            diagnostic_task: None,
            admitted: false,
            video_sid: String::new(),
        }
    }

    fn admit(&mut self, admitted: bool) {
        if admitted
            && !self.admitted
            && let Ok(mut last) = self.last_frame.lock()
        {
            *last = Instant::now();
        }
        self.admitted = admitted;
    }
    fn begin_video(
        &mut self,
        timing: Option<Arc<crate::av_qualification::Events>>,
    ) -> (Picture, Arc<Presentation>) {
        // Cancellation cannot interrupt a synchronous conversion already in
        // progress. A replacement pump owns a new mailbox so a late old result
        // cannot overwrite the current source/reconnect generation.
        self.picture = Arc::default();
        self.presentation = Arc::new(Presentation {
            timing,
            ..Default::default()
        });
        (self.picture.clone(), self.presentation.clone())
    }
}

struct Pump(JoinHandle<()>, Instant);
impl Pump {
    fn new(task: JoinHandle<()>) -> Self {
        Self(task, Instant::now() + Duration::from_secs(1))
    }
    fn should_wait(&self, now: Instant) -> bool {
        !self.0.is_finished() || now < self.1
    }
}
fn retain_subscribed_pumps(pumps: &mut HashMap<String, Pump>, subscribed: &HashSet<String>) {
    pumps.retain(|sid, _| subscribed.contains(sid));
}
impl Drop for Pump {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct PreviewImage {
    sid: String,
    revision: String,
    picture: Picture,
    job: Pump,
    loaded: Arc<AtomicBool>,
    attempted: Instant,
}

fn video_kind(source: TrackSource) -> Option<Kind> {
    match source {
        TrackSource::Screenshare => Some(Kind::Screen),
        TrackSource::Camera => Some(Kind::Camera),
        _ => None,
    }
}

fn stream_publications<'a>(
    publications: impl Iterator<Item = &'a RemoteTrackPublication>,
    kind: Kind,
) -> impl Iterator<Item = &'a RemoteTrackPublication> {
    publications.filter(move |publication| {
        video_kind(publication.source()) == Some(kind)
            || (kind == Kind::Screen && publication.source() == TrackSource::ScreenshareAudio)
    })
}

fn stream_video<'a>(
    publications: impl Iterator<Item = &'a RemoteTrackPublication>,
    kind: Kind,
) -> Option<&'a RemoteTrackPublication> {
    publications
        .filter(|publication| {
            publication.kind() == TrackKind::Video && video_kind(publication.source()) == Some(kind)
        })
        .min_by_key(|publication| publication.sid().to_string())
}

#[derive(Clone)]
struct ReceivedCounters {
    bytes: u64,
    sampled: Instant,
    packets: u64,
    lost: i64,
    delay: f64,
    emitted: u64,
}

fn received_rate(previous: &ReceivedCounters, current: &ReceivedCounters) -> Option<u64> {
    let bytes = current.bytes.checked_sub(previous.bytes)?;
    let elapsed = current
        .sampled
        .checked_duration_since(previous.sampled)?
        .as_secs_f64();
    (elapsed > 0.0).then(|| (bytes as f64 * 8.0 / elapsed).round() as u64)
}

#[derive(Default)]
struct WatchAttributes {
    announced: HashMap<String, String>,
    dirty: bool,
}

impl WatchAttributes {
    fn stage(&mut self, next: &HashMap<String, String>) -> Option<HashMap<String, String>> {
        if !self.dirty && &self.announced == next {
            return None;
        }
        let mut changes = next.clone();
        for key in self.announced.keys() {
            if !next.contains_key(key) {
                changes.insert(key.clone(), String::new());
            }
        }
        // LiveKit may apply a request whose acknowledgment was lost. Retain
        // every possibly announced key until a successful update clears it.
        self.announced.extend(next.clone());
        self.dirty = true;
        Some(changes)
    }

    fn acknowledge(&mut self, next: HashMap<String, String>) {
        self.announced = next;
        self.dirty = false;
    }
}

pub struct Playback {
    timing: Option<Arc<crate::av_qualification::Events>>,
    watches: HashMap<String, Watch>,
    pumps: HashMap<String, Pump>,
    attributes: WatchAttributes,
    previews: HashMap<String, PreviewImage>,
    hevc: bool,
    av1: bool,
    h264: bool,
    measure_audio: bool,
    budget: crate::network::ReceiveBudget,
    budget_setting: Option<u64>,
    sampled: Instant,
    received: HashMap<String, ReceivedCounters>,
    recovery: Arc<AtomicU64>,
    observed_recovery: u64,
}

pub fn decoder_codecs() -> Vec<String> {
    #[cfg(windows)]
    let hardware = Codecs::new(
        gst::ElementFactory::find("d3d11av1dec").is_some()
            && std::env::var("PODETELAR_AV1_DECODER").as_deref() != Ok("software"),
        gst::ElementFactory::find("d3d11h265dec").is_some(),
        gst::ElementFactory::find("d3d11h264dec").is_some(),
    );
    // The macOS SDK factory already requires hardware VideoToolbox sessions.
    #[cfg(target_os = "macos")]
    let hardware = Codecs::new(true, true, true);
    #[cfg(not(any(windows, target_os = "macos")))]
    let hardware = Codecs::default();
    PeerConnectionFactory::default()
        .get_rtp_receiver_capabilities(MediaType::Video)
        .codecs
        .into_iter()
        .map(|codec| codec.mime_type.to_lowercase())
        // RTP capabilities include software dav1d on Windows. Only codecs with
        // an available platform hardware path may authorize a subscription.
        .filter(|mime| codec_policy::from_mime(mime).is_some_and(|codec| hardware.supports(codec)))
        .collect()
}

impl Playback {
    pub fn new() -> Self {
        let codecs = decoder_codecs();
        Self {
            timing: None,
            watches: HashMap::new(),
            pumps: HashMap::new(),
            attributes: WatchAttributes::default(),
            previews: HashMap::new(),
            measure_audio: false,
            budget: crate::network::ReceiveBudget::default(),
            budget_setting: None,
            sampled: Instant::now(),
            received: HashMap::new(),
            recovery: Arc::default(),
            observed_recovery: 0,
            av1: codecs.iter().any(|c| c == "video/av1"),
            hevc: codecs.iter().any(|c| c == "video/h265"),
            h264: codecs.iter().any(|c| c == "video/h264"),
        }
    }

    pub fn suspend(&mut self) {
        self.pumps.clear();
        self.previews.clear();
        self.received.clear();
        self.attributes.dirty = true;
        for watch in self.watches.values_mut() {
            watch.diagnostic_task = None;
            watch
                .presentation
                .diagnostics
                .open
                .store(false, Ordering::Relaxed);
            watch.since = Instant::now();
            if let Ok(mut last) = watch.last_frame.lock() {
                *last = Instant::now();
            }
            watch.received_bps.store(0, Ordering::Relaxed);
        }
    }

    pub fn recovery_signal(&self) -> Arc<AtomicU64> {
        self.recovery.clone()
    }

    pub fn set_budget(&mut self, bps: Option<u64>) {
        self.budget_setting = bps;
        self.budget.set(bps);
    }

    pub fn measure_audio(&mut self) {
        self.measure_audio = true;
    }

    pub fn set_volume(&mut self, id: &str, percent: u32) {
        if let Some(watch) = self.watches.get(id) {
            watch.volume.store(percent.min(100), Ordering::Relaxed);
        }
    }

    pub fn measure_av(&mut self, timing: Arc<crate::av_qualification::Events>) {
        self.timing = Some(timing);
    }

    pub fn compatibility_only(&mut self, enabled: bool) {
        if enabled {
            self.hevc = false;
            self.av1 = false;
        }
    }

    pub fn disable_av1(&mut self) {
        self.av1 = false;
    }

    pub fn decoders(&self) -> Codecs {
        Codecs::new(self.av1, self.hevc, self.h264)
    }

    pub fn watch(&mut self, id: String, kind: Kind, enabled: bool) -> Result<()> {
        if kind == Kind::Camera {
            return Ok(());
        }
        if enabled {
            if self.watches.is_empty() {
                self.budget.set(self.budget_setting);
            }
            anyhow::ensure!(
                self.h264 || self.hevc || self.av1,
                "No compatible hardware video decoder is available on this computer."
            );
            self.watches.entry(id).or_insert_with(Watch::new);
        } else if self.watches.remove(&id).is_some() {
            // Restore the existing still without requesting another capture.
            self.previews.remove(&id);
        }
        Ok(())
    }

    async fn sample_budget(&mut self, room: &Room) {
        if self.sampled.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.sampled = Instant::now();
        let mut jobs = Vec::new();
        for participant in room.remote_participants().values() {
            for publication in participant.track_publications().values() {
                let Some(kind) = video_kind(publication.source()) else {
                    continue;
                };
                let owner = kind.stream_id(participant.identity().as_str());
                if let Some(RemoteTrack::Video(track)) = publication.track()
                    && self
                        .watches
                        .get(&owner)
                        .is_some_and(|watch| watch.video_sid == publication.sid().as_str())
                {
                    let sid = publication.sid().to_string();
                    jobs.push(async move {
                        (
                            owner,
                            sid,
                            tokio::time::timeout(Duration::from_millis(250), track.get_stats())
                                .await,
                        )
                    });
                }
            }
        }
        let mut packets = 0_u64;
        let mut lost = 0_u64;
        let mut delay = 0.0_f64;
        let mut emitted = 0_u64;
        let mut current = HashSet::new();
        let mut rates = HashMap::<String, u64>::new();
        for (owner, sid, result) in futures_util::future::join_all(jobs).await {
            let Ok(Ok(stats)) = result else {
                continue;
            };
            for stat in stats {
                if let livekit::webrtc::stats::RtcStats::InboundRtp(stat) = stat {
                    let key = format!("{sid}/{}", stat.rtc.id);
                    current.insert(key.clone());
                    let sample = ReceivedCounters {
                        bytes: stat.inbound.bytes_received,
                        sampled: Instant::now(),
                        packets: stat.received.packets_received,
                        lost: stat.received.packets_lost,
                        delay: stat.inbound.jitter_buffer_delay,
                        emitted: stat.inbound.jitter_buffer_emitted_count,
                    };
                    if let Some(previous) = self.received.insert(key, sample.clone())
                        && sample.packets >= previous.packets
                        && sample.lost >= previous.lost
                        && sample.delay >= previous.delay
                        && sample.emitted >= previous.emitted
                    {
                        if let Some(rate) = received_rate(&previous, &sample) {
                            let total = rates.entry(owner.clone()).or_default();
                            *total = total.saturating_add(rate);
                        }
                        packets += sample.packets - previous.packets;
                        lost += (sample.lost - previous.lost) as u64;
                        delay += sample.delay - previous.delay;
                        emitted += sample.emitted - previous.emitted;
                    }
                }
            }
        }
        self.received.retain(|sid, _| current.contains(sid));
        for (owner, watch) in &self.watches {
            watch
                .received_bps
                .store(rates.get(owner).copied().unwrap_or(0), Ordering::Relaxed);
        }
        self.budget.observe(
            (packets + lost > 0).then(|| lost as f64 / (packets + lost) as f64),
            (emitted > 0).then(|| delay / emitted as f64),
        );
    }

    pub async fn reconcile(
        &mut self,
        room: &Room,
        admission: &crate::admission::Admission,
    ) -> Result<Vec<Tile>> {
        let recovery = self.recovery.load(Ordering::Acquire);
        if recovery != self.observed_recovery {
            self.suspend();
            self.observed_recovery = recovery;
        }
        if room.connection_state() != ConnectionState::Connected {
            self.suspend();
            return Ok(Vec::new());
        }
        self.sample_budget(room).await;
        let participants: Vec<_> = room
            .remote_participants()
            .into_values()
            .map(|participant| {
                let publications = participant.track_publications();
                (participant, publications)
            })
            .collect();
        let streams = || {
            participants.iter().flat_map(|(participant, publications)| {
                Kind::ALL.map(|kind| (participant, publications, kind))
            })
        };
        let decoders = self.decoders();
        let mut selected = Vec::new();
        for (participant, publications, kind) in streams() {
            let id = kind.stream_id(participant.identity().as_str());
            let Some(video) = stream_video(publications.values(), kind) else {
                continue;
            };
            if kind == Kind::Camera {
                // Keep the SDK's default subscriptions off. Camera publications
                // are selected here so they still obey hardware and budget policy.
                self.watches.entry(id.clone()).or_insert_with(Watch::new);
                if codec_policy::from_mime(&video.mime_type())
                    .is_none_or(|codec| !decoders.supports(codec))
                {
                    continue;
                }
            }
            if self.watches.contains_key(&id) {
                selected.push((kind == Kind::Camera, id));
            }
        }
        // Explicit screen watches keep their place when a camera comes online.
        selected.sort();
        selected.truncate(self.budget.max_streams());
        let allowed: HashSet<_> = selected.into_iter().map(|(_, id)| id).collect();
        let cap = self.budget.per_stream(allowed.len());
        let mut live = HashSet::new();
        let mut tiles = Vec::new();
        let mut pumps = HashSet::new();
        let mut announce = HashMap::new();
        announce.insert(codec_policy::CAPABILITIES.to_owned(), decoders.encode());
        announce.insert(
            codec_policy::HARDWARE_CAPABILITIES.to_owned(),
            decoders.encode(),
        );
        for (participant, publications, kind) in streams() {
            let owner = participant.identity();
            let id = kind.stream_id(owner.as_str());
            if kind == Kind::Screen && self.watches.contains_key(&id) {
                announce.insert(
                    format!("{}{id}", codec_policy::DECODE_PREFIX),
                    decoders.encode(),
                );
            }
            let Some(video) = stream_video(publications.values(), kind) else {
                self.previews.remove(&id);
                for publication in stream_publications(publications.values(), kind) {
                    apply_subscription(publication, false);
                }
                // Manual screen watches survive a codec/source replacement.
                if kind == Kind::Screen && self.watches.contains_key(&id) {
                    live.insert(id);
                }
                continue;
            };
            if self
                .previews
                .get(&id)
                .is_some_and(|preview| preview.sid != video.sid().as_str())
            {
                self.previews.remove(&id);
            }
            live.insert(id.clone());
            if let Some(watch) = self.watches.get_mut(&id) {
                watch.admit(allowed.contains(&id));
                if watch.video_sid != video.sid().as_str() {
                    watch.video_sid = video.sid().to_string();
                    watch.since = Instant::now();
                    watch.picture = Arc::default();
                    watch.presentation = Arc::default();
                    if let Ok(mut last) = watch.last_frame.lock() {
                        *last = Instant::now();
                    }
                }
                if allowed.contains(&id) {
                    announce.insert(
                        format!("{WATCH_PREFIX}{id}"),
                        if codec_policy::from_mime(&video.mime_type())
                            .is_none_or(|codec| !decoders.supports(codec))
                        {
                            "h264"
                        } else {
                            codec_policy::name(codec_policy::from_mime(&video.mime_type()).unwrap())
                        }
                        .to_owned(),
                    );
                    announce.insert(format!("{LIMIT_PREFIX}{id}"), cap.to_string());
                }
            }
            if !self.watches.contains_key(&id) {
                let descriptor = participant
                    .attributes()
                    .get(kind.attribute())
                    .and_then(|value| serde_json::from_str::<serde_json::Value>(value).ok());
                if let Some(descriptor) = descriptor
                    && descriptor.get("trackSid").and_then(|v| v.as_str())
                        == Some(video.sid().as_str())
                    && let Some(revision) = descriptor.get("revision").and_then(|v| v.as_str())
                    && self.previews.get(&id).is_none_or(|old| {
                        old.revision != revision
                            || (old.job.0.is_finished()
                                && !old.loaded.load(Ordering::Acquire)
                                && old.attempted.elapsed() >= Duration::from_secs(2))
                    })
                {
                    let picture: Picture = Arc::default();
                    let latest = picture.clone();
                    let loaded = Arc::new(AtomicBool::new(false));
                    let complete = loaded.clone();
                    let admission = admission.clone();
                    let owner = owner.to_string();
                    let revision = revision.to_owned();
                    let requested = revision.clone();
                    let job = tokio::spawn(async move {
                        if let Ok(image) = admission.get_preview(kind, &owner, &requested).await
                            && let Ok(mut slot) = latest.lock()
                        {
                            *slot = Some(Arc::new(image));
                            complete.store(true, Ordering::Release);
                        }
                    });
                    self.previews.insert(
                        id.clone(),
                        PreviewImage {
                            sid: video.sid().to_string(),
                            revision,
                            picture,
                            job: Pump::new(job),
                            loaded,
                            attempted: Instant::now(),
                        },
                    );
                }
            }
            let watching = self.watches.contains_key(&id);
            let compatible = self.watches.contains_key(&id) && {
                codec_policy::from_mime(&video.mime_type())
                    .is_some_and(|codec| decoders.supports(codec))
            };
            let admitted = allowed.contains(&id);
            for publication in stream_publications(publications.values(), kind) {
                let belongs = publication.sid() == video.sid()
                    || (video.source() == TrackSource::Screenshare
                        && publication.source() == TrackSource::ScreenshareAudio);
                let enabled = watching && compatible && admitted && belongs;
                apply_subscription(publication, enabled);
                let sid = publication.sid().to_string();
                if !enabled {
                    continue;
                }
                pumps.insert(sid.clone());
                if self
                    .pumps
                    .get(&sid)
                    .is_some_and(|pump| pump.should_wait(Instant::now()))
                {
                    continue;
                }
                let Some(track) = publication.track() else {
                    continue;
                };
                let watch = self
                    .watches
                    .get_mut(&id)
                    .context("Missing playback request.")?;
                track.set_minimum_playout_delay(MINIMUM_PLAYOUT_DELAY);
                let task = match track {
                    RemoteTrack::Video(track) => {
                        let (picture, presentation) = watch.begin_video(self.timing.clone());
                        watch.diagnostic_task =
                            Some(Pump::new(tokio::spawn(crate::stream_diagnostics::viewer(
                                admission.clone(),
                                owner.to_string(),
                                sid.clone(),
                                presentation.clone(),
                                watch.frames.clone(),
                                watch.received_bps.clone(),
                                track.clone(),
                            ))));
                        let frames = watch.frames.clone();
                        let last_frame = watch.last_frame.clone();
                        #[cfg(feature = "performance-experiments")]
                        let lifetime = crate::resource_experiment::VideoTask::start();
                        tokio::spawn(async move {
                            #[cfg(feature = "performance-experiments")]
                            let _lifetime = lifetime;
                            let mut image_pool = crate::video_image::ImagePool::default();
                            #[cfg(feature = "performance-experiments")]
                            let pooled = std::env::var("PODETELAR_IMAGE_POOL")
                                .is_ok_and(|value| value == "1");
                            #[cfg(not(feature = "performance-experiments"))]
                            let pooled = true;
                            #[cfg(feature = "performance-experiments")]
                            let fallback = std::env::var("PODETELAR_IMAGE_FALLBACK")
                                .is_ok_and(|value| value == "1");
                            let mut stream = NativeVideoStream::with_options(
                                track.rtc_track(),
                                NativeVideoStreamOptions {
                                    queue_size_frames: Some(1),
                                },
                            );
                            while let Some(frame) = stream.next().await {
                                // Bound each poll to one frame even when the
                                // latest-frame queue stays ready under load.
                                // Abort/control/audio work must get a turn.
                                tokio::task::yield_now().await;
                                let width = frame.buffer.width();
                                let height = frame.buffer.height();
                                if width > 3840
                                    || height > 3840
                                    || width as u64 * height as u64 > 3840 * 2160
                                {
                                    break;
                                }
                                presentation.width.store(width, Ordering::Relaxed);
                                presentation.height.store(height, Ordering::Relaxed);
                                frames.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut last) = last_frame.lock() {
                                    *last = Instant::now();
                                }
                                if !presentation.active() {
                                    #[cfg(feature = "performance-experiments")]
                                    if let Ok(mut latest) = presentation.planar.lock() {
                                        *latest = None;
                                    }
                                    if let Ok(mut latest) = picture.lock() {
                                        *latest = None;
                                    }
                                    image_pool.clear();
                                    continue;
                                }
                                #[cfg(feature = "performance-experiments")]
                                let frame = if crate::planar_experiment::enabled() {
                                    match crate::planar_experiment::Picture::prepare(frame.buffer) {
                                        Ok(planar) => {
                                            image_pool.clear();
                                            // Never let an older RGBA mailbox replace this newer planar frame.
                                            if let Ok(mut latest) = picture.lock() {
                                                *latest = None;
                                            }
                                            presentation.converted.fetch_add(1, Ordering::Relaxed);
                                            if let Ok(mut latest) = presentation.planar.lock() {
                                                *latest = Some(planar);
                                            }
                                            continue;
                                        }
                                        Err(buffer) => {
                                            if let Ok(mut latest) = presentation.planar.lock() {
                                                *latest = None;
                                            }
                                            livekit::webrtc::video_frame::VideoFrame {
                                                buffer,
                                                ..frame
                                            }
                                        }
                                    }
                                } else {
                                    frame
                                };
                                if pooled {
                                    let mut image = image_pool.convert(frame.buffer.as_ref());
                                    if image.is_none() {
                                        // Release an overwritten mailbox image before retrying;
                                        // an egui-owned image still prevents exclusive mutation.
                                        if let Ok(mut latest) = picture.lock() {
                                            *latest = None;
                                        }
                                        image = image_pool.convert(frame.buffer.as_ref());
                                    }
                                    #[cfg(feature = "performance-experiments")]
                                    let image = image.or_else(|| {
                                        if fallback {
                                            image_pool.allocate_fallback(frame.buffer.as_ref())
                                        } else {
                                            None
                                        }
                                    });
                                    if let Some(image) = image {
                                        presentation.publish(&picture, image);
                                    } else if let Ok(mut latest) = picture.lock() {
                                        *latest = None;
                                    }
                                    continue;
                                }
                                #[cfg(feature = "performance-experiments")]
                                let image = if let Some(jobs) = conversion_jobs() {
                                    let Ok(permit) = jobs.clone().acquire_owned().await else {
                                        break;
                                    };
                                    let Ok(image) = tokio::task::spawn_blocking(move || {
                                        let _permit = permit;
                                        crate::video_image::to_color_image(frame.buffer.as_ref())
                                    })
                                    .await
                                    else {
                                        break;
                                    };
                                    image
                                } else {
                                    crate::video_image::to_color_image(frame.buffer.as_ref())
                                };
                                #[cfg(not(feature = "performance-experiments"))]
                                let image =
                                    crate::video_image::to_color_image(frame.buffer.as_ref());
                                presentation.publish(&picture, Arc::new(image));
                            }
                        })
                    }
                    RemoteTrack::Audio(track) => {
                        let generation = track.native_playback_generation();
                        let volume = watch.volume.clone();
                        let metrics = watch.audio.clone();
                        watch.error = Arc::default();
                        let error = watch.error.clone();
                        let measure = self.measure_audio;
                        tokio::spawn(async move {
                            if audio(track, generation, volume, metrics, measure, error.clone())
                                .await
                                .is_err()
                                && let Ok(mut message) = error.lock()
                            {
                                *message =
                                    "Audio output is unavailable. Retrying automatically.".into();
                            }
                        })
                    }
                };
                self.pumps.insert(sid, Pump::new(task));
            }
            let watch = self.watches.get(&id);
            tiles.push(Tile {
                id: id.clone(),
                kind,
                name: participant.name(),
                codec: video.mime_type(),
                watching,
                picture: watch
                    .map(|w| w.picture.clone())
                    .or_else(|| self.previews.get(&id).map(|preview| preview.picture.clone()))
                    .unwrap_or_default(),
                presentation: watch.map(|w| w.presentation.clone()).unwrap_or_default(),
                frames: watch.map(|w| w.frames.clone()).unwrap_or_default(),
                received_bps: watch.map(|w|w.received_bps.clone()).unwrap_or_default(),
                audio: watch.map(|w| w.audio.clone()).unwrap_or_default(),
                volume: watch
                    .map(|w| w.volume.clone())
                    .unwrap_or_else(|| Arc::new(AtomicU32::new(100))),
                status: if watching && !compatible {
                    "Negotiating a compatible codec…".into()
                } else if watching && !admitted {
                    "Paused by your watching budget. Stop another stream or adjust the connection limit.".into()
                } else if let Some(watch) = watch {
                    let error = watch.error.lock().map(|e| e.clone()).unwrap_or_default();
                    if !error.is_empty() { error } else if watch.last_frame.lock().is_ok_and(|last| last.elapsed() > Duration::from_secs(12)) {
                        "No video frames arrived. Check your connection or choose a lower frame rate.".into()
                    } else { String::new() }
                } else { String::new() },
            });
        }
        self.previews.retain(|id, _| live.contains(id));
        self.watches.retain(|id, _| live.contains(id));
        retain_subscribed_pumps(&mut self.pumps, &pumps);
        for watch in self.watches.values_mut() {
            if !self.pumps.contains_key(&watch.video_sid) {
                watch.diagnostic_task = None;
                watch
                    .presentation
                    .diagnostics
                    .open
                    .store(false, Ordering::Relaxed);
            }
        }
        if let Some(changes) = self.attributes.stage(&announce) {
            tokio::time::timeout(
                Duration::from_secs(3),
                room.local_participant().set_attributes(changes),
            )
            .await
            .context("Watch request timed out.")?
            .map_err(|_| {
                anyhow::anyhow!("Could not update watching preferences. Rejoin the room.")
            })?;
            self.attributes.acknowledge(announce);
        }
        tiles.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(tiles)
    }
}

pub(crate) struct AudioPipeline(pub(crate) gst::Pipeline);
impl Drop for AudioPipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

async fn audio(
    track: RemoteAudioTrack,
    generation: u64,
    volume: Arc<AtomicU32>,
    metrics: Arc<Mutex<crate::audio::Metrics>>,
    measure: bool,
    status: Arc<Mutex<String>>,
) -> Result<()> {
    let Some(playing) = crate::native_output::PlayingTrack::new(
        track.clone(),
        generation,
        volume.load(Ordering::Relaxed),
    )?
    else {
        return Ok(());
    };
    // The bounded pre-gain tap measures receive PCM. Only the post-gain WebRTC
    // mix reaches direct or converted device output.
    let mut stream = NativeAudioStream::with_options(
        track.rtc_track(),
        48000,
        2,
        NativeAudioStreamOptions {
            queue_size_frames: Some(5),
        },
    );
    let mut refresh = tokio::time::interval(Duration::from_millis(50));
    let mut meter = crate::audio::Meter::default();
    loop {
        tokio::select! {
            _ = refresh.tick() => {
                match playing.refresh(volume.load(Ordering::Relaxed))? {
                    crate::native_output::OutputState::Ended => break,
                    state => if let Ok(mut message) = status.lock() {
                        *message = if state == crate::native_output::OutputState::Playing { String::new() }
                            else { "Audio output is unavailable. Retrying automatically.".into() };
                    }
                }
            }
            frame = stream.next() => {
                let Some(frame) = frame else { break };
                if let Ok(mut metrics) = metrics.lock() {
                    metrics.frames += frame.samples_per_channel as u64;
                    for channels in frame.data.chunks_exact(2) {
                        metrics.peak = metrics.peak.max(channels[0].unsigned_abs() as f64 / 32768.0);
                        metrics.channel_difference_peak = metrics.channel_difference_peak.max(
                            (channels[0] as f64 - channels[1] as f64).abs() / 32768.0,
                        );
                    }
                    if measure { meter.push(&frame.data, &mut metrics.tones); }
                }
            }
        }
    }
    Ok(())
}

// Historical GStreamer comparison fixture; standard stream playback uses WebRTC.
// low-latency optimizes the WASAPI device period, but does not bound the
// GstAudioBaseSink ring buffer. Its 200 ms default is additional to NetEQ and
// the appsrc/backlog queues and is invisible to playback_queue_ms. Keep a
// small requested cushion without retaining that default-sized audio tail.
// Actual device buffering may be rounded up by the driver. This is a latency
// bound request, not a physical A/V synchronization guarantee.
pub(crate) fn audio_pipeline() -> Result<AudioPipeline> {
    let pipeline = gst::parse::launch("appsrc name=pcm is-live=true format=time do-timestamp=true block=false max-bytes=38400 ! audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved ! queue name=backlog max-size-time=100000000 max-size-bytes=38400 max-size-buffers=10 leaky=downstream ! audioconvert ! audioresample ! volume name=level ! wasapi2sink name=device low-latency=true buffer-time=40000 sync=false")?
        .downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("Invalid native playback pipeline."))?;
    Ok(AudioPipeline(pipeline))
}

pub(crate) fn audio_buffer(samples: Vec<i16>) -> gst::Buffer {
    #[cfg(target_endian = "little")]
    {
        struct Samples(Vec<i16>);
        impl AsMut<[u8]> for Samples {
            fn as_mut(&mut self) -> &mut [u8] {
                bytemuck::cast_slice_mut(&mut self.0)
            }
        }
        gst::Buffer::from_mut_slice(Samples(samples))
    }
    #[cfg(not(target_endian = "little"))]
    gst::Buffer::from_mut_slice(
        samples
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

/// Every connected member constrains hardware compatibility, including previews.
/// None means pending/older capabilities, never an inferred H.264-only decoder.
pub fn room_codecs(room: &Room) -> Option<Codecs> {
    Codecs::common(room.remote_participants().values().map(|participant| {
        participant
            .attributes()
            .get(codec_policy::HARDWARE_CAPABILITIES)
            .and_then(|value| Codecs::parse(value))
    }))
}

/// A bounded, quiet local fixture exercises exclusion of our native playback process.
pub fn qualification_tone() -> Result<AudioPipeline> {
    let sink = if cfg!(target_os = "macos") {
        "osxaudiosink"
    } else {
        "wasapi2sink low-latency=true"
    };
    let pipeline = gst::parse::launch(&format!("audiotestsrc is-live=true freq=1320 volume=0.02 samplesperbuffer=480 ! audio/x-raw,rate=48000,channels=2 ! {sink}"))?
        .downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("Invalid playback fixture."))?;
    let pipeline = AudioPipeline(pipeline);
    pipeline.0.set_state(gst::State::Playing).map_err(|_| {
        let kind = pipeline
            .0
            .bus()
            .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
            .and_then(|message| {
                if let gst::MessageView::Error(error) = message.view() {
                    error.error().kind::<gst::ResourceError>()
                } else {
                    None
                }
            });
        anyhow::anyhow!(
            "Native audio output could not start ({kind:?}). Check the default playback device."
        )
    })?;
    Ok(pipeline)
}

/// A limit applies only while the same participant also requests this publisher.
/// The minimum watcher allowance is shared by the single encoder, not per viewer.
pub fn requested_cap(room: &Room, kind: Kind) -> Option<u64> {
    watcher_demand(room, kind, None).1
}

/// A screen's existing Watch announcements also signal demand for its live media.
/// The cap still applies to every admitted watcher during codec negotiation.
pub fn watcher_demand(room: &Room, kind: Kind, codec: Option<Codec>) -> (bool, Option<u64>) {
    let identity = room.local_participant().identity();
    let id = kind.stream_id(identity.as_str());
    let watch = format!("{WATCH_PREFIX}{id}");
    let limit = format!("{LIMIT_PREFIX}{id}");
    let mut wanted = false;
    let mut cap = None;
    for participant in room.remote_participants().values() {
        let attributes = participant.attributes();
        let Some(requested) = attributes.get(&watch).map(String::as_str) else {
            continue;
        };
        if !matches!(requested, "hevc" | "h264" | "av1") {
            continue;
        }
        wanted |= codec.is_none_or(|codec| requested == codec_policy::name(codec));
        if let Some(allowance) = attributes
            .get(&limit)
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|bps| (64_000..=100_000_000).contains(bps))
        {
            cap = Some(cap.map_or(allowance, |current: u64| current.min(allowance)));
        }
    }
    (wanted, cap)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_clears_a_watch_even_if_the_start_acknowledgment_was_lost() {
        let mut attributes = WatchAttributes::default();
        let idle = HashMap::from([(codec_policy::CAPABILITIES.to_owned(), "h264".to_owned())]);
        let mut watch = idle.clone();
        let key = format!("{WATCH_PREFIX}publisher");
        watch.insert(key.clone(), "h264".to_owned());

        attributes.stage(&idle).unwrap();
        attributes.acknowledge(idle.clone());
        assert_eq!(attributes.stage(&watch), Some(watch));
        // The start may have reached LiveKit. A Stop must clear its key even
        // without a confirmed start, and retry until the clear is confirmed.
        let mut cleared = idle.clone();
        cleared.insert(key, String::new());
        assert_eq!(attributes.stage(&idle), Some(cleared.clone()));
        assert_eq!(attributes.stage(&idle), Some(cleared));
        attributes.acknowledge(idle.clone());
        assert_eq!(attributes.stage(&idle), None);
    }

    #[tokio::test]
    async fn completed_subscribed_task_retains_backoff_until_replacement_is_due() {
        let task = tokio::spawn(async {});
        let mut tasks = HashMap::from([("audio".to_owned(), Pump::new(task))]);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !tasks["audio"].0.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture task completes");
        let id = tasks["audio"].0.id();
        let deadline = tasks["audio"].1;
        retain_subscribed_pumps(&mut tasks, &HashSet::from(["audio".to_owned()]));
        assert_eq!(tasks["audio"].0.id(), id);
        assert!(tasks["audio"].should_wait(deadline - Duration::from_millis(1)));
        assert!(!tasks["audio"].should_wait(deadline));
        retain_subscribed_pumps(&mut tasks, &HashSet::new());
        assert!(
            tasks.is_empty(),
            "unsubscription still discards the task immediately"
        );
    }
    #[test]
    fn replacement_video_keeps_late_old_results_out_of_the_current_mailbox() {
        let mut watch = Watch {
            picture: Arc::default(),
            presentation: Arc::default(),
            frames: Arc::new(AtomicU64::new(7)),
            received_bps: Arc::default(),
            volume: Arc::new(AtomicU32::new(80)),
            since: Instant::now(),
            last_frame: Arc::new(Mutex::new(Instant::now())),
            audio: Arc::default(),
            error: Arc::default(),
            diagnostic_task: None,
            admitted: false,
            video_sid: "synthetic-track".into(),
        };
        let (old_picture, old_presentation) = watch.begin_video(None);
        let (current_picture, current_presentation) = watch.begin_video(None);
        current_presentation.publish(
            &current_picture,
            Arc::new(egui::ColorImage::filled([2, 2], egui::Color32::RED)),
        );
        old_presentation.publish(
            &old_picture,
            Arc::new(egui::ColorImage::filled([2, 2], egui::Color32::BLACK)),
        );
        assert!(Arc::ptr_eq(&watch.picture, &current_picture));
        assert_eq!(
            watch.picture.lock().unwrap().as_ref().unwrap().pixels[0],
            egui::Color32::RED
        );
        assert_eq!(
            old_picture.lock().unwrap().as_ref().unwrap().pixels[0],
            egui::Color32::BLACK
        );
        assert_eq!(watch.frames.load(Ordering::Relaxed), 7);
        assert_eq!(watch.volume.load(Ordering::Relaxed), 80);
        *watch.last_frame.lock().unwrap() = Instant::now() - Duration::from_secs(20);
        watch.admit(true);
        assert!(watch.last_frame.lock().unwrap().elapsed() < Duration::from_secs(1));
    }
    #[test]
    fn received_bitrate_uses_actual_elapsed_time_and_handles_counter_reset() {
        let now = Instant::now();
        let first = ReceivedCounters {
            bytes: 2_000_000,
            sampled: now,
            packets: 1,
            lost: 0,
            delay: 0.0,
            emitted: 1,
        };
        let mut next = first.clone();
        next.bytes = 4_000_000;
        next.sampled = now + Duration::from_secs(2);
        assert_eq!(received_rate(&first, &next), Some(8_000_000));
        next.bytes = 0;
        assert_eq!(received_rate(&first, &next), None);
        next.bytes = first.bytes;
        assert_eq!(received_rate(&first, &next), Some(0));
    }
}
