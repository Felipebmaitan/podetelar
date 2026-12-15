//! ScreenCaptureKit helper ownership and bounded raw-media transport (MIT).
mod titlebar;
use crate::sources::{Source, SourceInfo, Target};
use anyhow::{Context, Result, ensure};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSrc;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
};
pub(crate) use titlebar::Titlebar;

pub fn has_capture_permission() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    unsafe { CGPreflightScreenCaptureAccess() }
}

pub fn request_capture_permission() {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGRequestScreenCaptureAccess() -> bool;
    }
    // The GUI, rather than an ephemeral capture process, owns the permission.
    if !has_capture_permission() {
        unsafe {
            let _ = CGRequestScreenCaptureAccess();
        }
    }
}

fn same_file(left: &std::path::Path, right: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if left == right {
        return true;
    }
    match (std::fs::metadata(left), std::fs::metadata(right)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

fn resolve_helper(exe: &std::path::Path, dev_fallback: &std::path::Path) -> std::path::PathBuf {
    if let Some(helper) = exe
        .ancestors()
        .filter(|path| path.file_name().is_some_and(|name| name == "Contents"))
        .map(|path| path.join("MacOS/PodeTelar"))
        .find(|path| path.is_file() && !same_file(path, exe))
    {
        return helper;
    }
    dev_fallback.to_path_buf()
}

fn helper() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    let fallback = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.local/macos/PodeTelar.app/Contents/MacOS/PodeTelar");
    Ok(resolve_helper(&exe, &fallback))
}

pub fn default_output_uid() -> Result<Option<String>> {
    use std::ffi::{CStr, c_char, c_void};

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const AUDIO_OBJECT_SYSTEM_OBJECT: u32 = 1;
    const AUDIO_OBJECT_UNKNOWN: u32 = 0;
    const AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: u32 = u32::from_be_bytes(*b"dOut");
    const AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
    const AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;
    const AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = u32::from_be_bytes(*b"uid ");
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

    #[link(name = "CoreAudio", kind = "framework")]
    unsafe extern "C" {
        fn AudioObjectGetPropertyData(
            in_object_id: u32,
            in_address: *const AudioObjectPropertyAddress,
            in_qualifier_data_size: u32,
            in_qualifier_data: *const c_void,
            io_data_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
        fn CFStringGetLength(the_string: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
    }

    struct CfRef(*const c_void);
    impl Drop for CfRef {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    let mut address = AudioObjectPropertyAddress {
        selector: AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
        scope: AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        element: AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut device = AUDIO_OBJECT_UNKNOWN;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            AUDIO_OBJECT_SYSTEM_OBJECT,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            (&mut device as *mut u32).cast(),
        )
    };
    ensure!(status == 0, "CoreAudio default output query failed.");
    if device == AUDIO_OBJECT_UNKNOWN {
        return Ok(None);
    }

    address.selector = AUDIO_DEVICE_PROPERTY_DEVICE_UID;
    let mut uid_ptr: *const c_void = std::ptr::null();
    size = std::mem::size_of::<*const c_void>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device,
            &address,
            0,
            std::ptr::null(),
            &mut size,
            (&mut uid_ptr as *mut *const c_void).cast(),
        )
    };
    ensure!(
        status == 0 && !uid_ptr.is_null(),
        "CoreAudio output device UID unavailable."
    );
    let _guard = CfRef(uid_ptr);

    let length = unsafe { CFStringGetLength(uid_ptr) };
    ensure!(length >= 0, "Invalid CoreAudio output device UID.");
    if length == 0 {
        return Ok(None);
    }
    let max_size = unsafe { CFStringGetMaximumSizeForEncoding(length, CF_STRING_ENCODING_UTF8) };
    ensure!(
        max_size > 0 && max_size <= 4096,
        "CoreAudio output device UID is too large."
    );
    let mut buffer = vec![0 as c_char; max_size as usize + 1];
    let ok = unsafe {
        CFStringGetCString(
            uid_ptr,
            buffer.as_mut_ptr(),
            buffer.len() as isize,
            CF_STRING_ENCODING_UTF8,
        )
    };
    ensure!(ok != 0, "Could not decode CoreAudio output device UID.");
    let uid = unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_str()
        .context("Invalid UTF-8 in CoreAudio output device UID.")?
        .to_owned();
    Ok((!uid.is_empty()).then_some(uid))
}

struct BoundedProbe {
    requests: std::sync::mpsc::SyncSender<std::sync::mpsc::SyncSender<Result<Option<String>>>>,
}

impl BoundedProbe {
    fn new(name: &str, query: fn() -> Result<Option<String>>) -> Self {
        let (tx, rx) =
            std::sync::mpsc::sync_channel::<std::sync::mpsc::SyncSender<Result<Option<String>>>>(0);
        let _ = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while let Ok(reply) = rx.recv() {
                    let _ = reply.send(query());
                }
            });
        Self { requests: tx }
    }

    fn query(&self, timeout: std::time::Duration) -> Result<Option<String>> {
        use std::sync::mpsc::{TrySendError, sync_channel};
        let deadline = std::time::Instant::now() + timeout;
        let (reply_tx, reply_rx) = sync_channel(1);
        loop {
            match self.requests.try_send(reply_tx.clone()) {
                Ok(()) => break,
                Err(TrySendError::Full(_)) => {
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        anyhow::bail!("CoreAudio default output query timed out.");
                    }
                    std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
                }
                Err(TrySendError::Disconnected(_)) => {
                    anyhow::bail!("CoreAudio route probe unavailable.");
                }
            }
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        reply_rx
            .recv_timeout(remaining)
            .map_err(|_| anyhow::anyhow!("CoreAudio default output query timed out."))?
    }
}

pub fn default_output_uid_within(timeout: std::time::Duration) -> Result<Option<String>> {
    static PROBE: std::sync::OnceLock<BoundedProbe> = std::sync::OnceLock::new();
    PROBE
        .get_or_init(|| BoundedProbe::new("podetelar-coreaudio-route", default_output_uid))
        .query(timeout)
}
fn spawn(action: &str, request: &Value) -> Result<Child> {
    let mut child = Command::new(helper()?)
        .arg(action)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("macOS capture helper unavailable.")?;
    let result = (|| -> Result<()> {
        let mut input = child.stdin.take().context("Missing capture input.")?;
        input.write_all(&serde_json::to_vec(request)?)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}
pub fn query<T: serde::de::DeserializeOwned>(action: &str, request: Value) -> Result<T> {
    query_cancellable(action, request, None)
}

pub fn query_cancellable<T: serde::de::DeserializeOwned>(
    action: &str,
    request: Value,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<T> {
    // ScreenCaptureKit can wait indefinitely for permission/a dead system service.
    // Always retain and reap the helper, including read errors, cancellations, and timeouts.
    if cancel.is_some_and(|cancelled| cancelled()) {
        anyhow::bail!("macOS capture query was cancelled.");
    }
    let mut child = spawn(action, &request)?;
    let output = child.stdout.take().context("Missing helper output.")?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        output
            .take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let status = loop {
        if cancel.is_some_and(|cancelled| cancelled()) {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("macOS helper reader stopped."))??;
    // ScreenCapture.swift reserves EX_NOPERM for capture authorization.
    if status.and_then(|s| s.code()) == Some(77) {
        return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into());
    }
    ensure!(
        status.is_some_and(|s| s.success()) && bytes.len() <= 1024 * 1024,
        "macOS screen recording permission or capture source unavailable."
    );
    serde_json::from_slice(&bytes).context("Invalid macOS helper response.")
}

#[derive(Deserialize)]
struct Item {
    kind: String,
    id: u32,
    label: String,
    width: u32,
    height: u32,
    pid: u32,
}
pub fn discover() -> crate::sources::Discovery {
    discover_cancellable(None)
}
pub fn discover_cancellable(cancel: Option<&dyn Fn() -> bool>) -> crate::sources::Discovery {
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, Vec<Source>)>> =
        std::sync::Mutex::new(None);
    let cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((at, sources)) = cache.as_ref()
        && at.elapsed() < std::time::Duration::from_millis(250)
    {
        return crate::sources::Discovery::Available(sources.clone());
    }
    drop(cache);
    let result = enumerate_now(cancel);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cancel.is_some_and(|cancelled| cancelled()) {
        return crate::sources::Discovery::Cancelled;
    }
    match result {
        Ok(sources) => {
            if sources.is_empty() && !has_capture_permission() {
                *cache = None;
                return crate::sources::Discovery::PermissionDenied;
            }
            *cache = Some((std::time::Instant::now(), sources.clone()));
            crate::sources::Discovery::Available(sources)
        }
        Err(error) => {
            *cache = None;
            if error
                .downcast_ref::<std::io::Error>()
                .is_none_or(|e| e.kind() != std::io::ErrorKind::PermissionDenied)
                && has_capture_permission()
            {
                crate::sources::Discovery::Unavailable
            } else {
                crate::sources::Discovery::PermissionDenied
            }
        }
    }
}
pub fn enumerate() -> Vec<Source> {
    match discover() {
        crate::sources::Discovery::Available(sources) => sources,
        crate::sources::Discovery::Cancelled
        | crate::sources::Discovery::PermissionDenied
        | crate::sources::Discovery::Unavailable => Vec::new(),
    }
}
fn enumerate_now(cancel: Option<&dyn Fn() -> bool>) -> Result<Vec<Source>> {
    Ok(
        query_cancellable::<Vec<Item>>("enumerate", json!({"action":"enumerate"}), cancel)?
            .into_iter()
            .map(|i| Source {
                info: SourceInfo {
                    id: format!("{}:{}", i.kind, i.id),
                    label: i.label,
                    width: i.width,
                    height: i.height,
                },
                target: if i.kind == "window" {
                    Target::Window {
                        handle: i.id as u64,
                        pid: i.pid,
                    }
                } else {
                    Target::Monitor(i.id as u64)
                },
            })
            .collect(),
    )
}
pub fn validate_status_cancellable(
    source: &Source,
    cancel: Option<&dyn Fn() -> bool>,
) -> crate::sources::Validation {
    use crate::sources::Validation;
    // Active validation includes minimized/off-Space windows so hiding or
    // switching Spaces does not tear down an active share.
    match &source.target {
        Target::Pattern | Target::Camera(_) => Validation::Valid,
        Target::Window { handle, pid } => {
            let (Ok(id), Ok(pid)) = (u32::try_from(*handle), i32::try_from(*pid)) else {
                return Validation::Missing;
            };
            match query_cancellable::<bool>(
                "validate",
                json!({"action": "validate", "kind": "window", "id": id, "pid": pid}),
                cancel,
            ) {
                Ok(true) => Validation::Valid,
                Ok(false) => Validation::Missing,
                Err(_) => Validation::TransientError,
            }
        }
        Target::Monitor(id) => {
            let Ok(id) = u32::try_from(*id) else {
                return Validation::Missing;
            };
            match query_cancellable::<bool>(
                "validate",
                json!({"action": "validate", "kind": "monitor", "id": id}),
                cancel,
            ) {
                Ok(true) => Validation::Valid,
                Ok(false) => Validation::Missing,
                Err(_) => Validation::TransientError,
            }
        }
    }
}
/// Drops before the pipeline: kill closes a blocked pipe, then join its reader.
/// appsrc never blocks, and only two frames can remain queued.
pub struct Capture {
    audio_inventory: Arc<AtomicU64>,
    child: Child,
    reader: Option<JoinHandle<()>>,
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
impl Capture {
    // The upper word changes at every filter boundary, even if the count
    // stays constant. Offset tags let the consumer discard queued old PCM.
    pub fn audio_inventory(&self) -> (u64, Option<usize>) {
        let state = self.audio_inventory.load(Ordering::Acquire);
        let count = state as u32;
        (
            state >> 32,
            (count != 0x7fff_ffff).then_some(count as usize),
        )
    }

    // A boundary can arrive between pulling a buffer and consuming it.
    // Recheck both the tagged generation and the live inventory.
    pub fn accepts_audio(&self, buffer: &gst::BufferRef, generation: u64) -> bool {
        let (current, applications) = self.audio_inventory();
        buffer.offset() == generation
            && current == generation
            && applications.is_some_and(|count| count > 0)
    }

    pub fn attach(
        pipeline: &gst::Pipeline,
        name: &str,
        action: &str,
        request: Value,
        caps: gst::Caps,
        max_packet: usize,
        fixed_packet: Option<usize>,
    ) -> Result<Self> {
        let source = pipeline
            .by_name(name)
            .context("Missing macOS media input.")?
            .downcast::<AppSrc>()
            .map_err(|_| anyhow::anyhow!("Invalid macOS media input."))?;
        configure_appsrc(&source, &caps);
        let mut child = spawn(action, &request)?;
        let mut output = child
            .stdout
            .take()
            .context("Missing macOS capture output.")?;
        let audio = action == "audio";
        let audio_inventory = Arc::new(AtomicU64::new(0));
        let inventory = audio_inventory.clone();
        let reader = std::thread::spawn(move || {
            let mut generation = 0_u64;
            loop {
                let mut header = [0; 4];
                if output.read_exact(&mut header).is_err() {
                    break;
                }
                let word = u32::from_le_bytes(header);
                if audio && word & 0x8000_0000 != 0 {
                    generation += 1;
                    inventory.store(
                        (generation << 32) | u64::from(word & 0x7fff_ffff),
                        Ordering::Release,
                    );
                    continue;
                }
                let size = word as usize;
                if size == 0 || size > max_packet || fixed_packet.is_some_and(|fixed| fixed != size)
                {
                    break;
                }
                let mut data = vec![0; size];
                if output.read_exact(&mut data).is_err() {
                    break;
                }
                let mut buffer = gst::Buffer::from_mut_slice(data);
                if audio {
                    buffer.make_mut().set_offset(generation);
                }
                if source.push_buffer(buffer).is_err() {
                    break;
                }
            }
            let _ = source.end_of_stream();
        });
        Ok(Self {
            audio_inventory,
            child,
            reader: Some(reader),
        })
    }
}

pub(crate) fn configure_appsrc(source: &AppSrc, caps: &gst::Caps) {
    source.set_caps(Some(caps));
    source.set_format(gst::Format::Time);
    source.set_property("is-live", true);
    source.set_property("do-timestamp", true);
    source.set_property("block", false);
    source.set_property("max-buffers", 2_u64);
    source.set_property_from_str("leaky-type", "downstream");
}

pub(crate) enum VideoCapture {
    Screen {
        _capture: Capture,
    },
    Camera {
        _capture: crate::sources::camera::macos::Capture,
    },
}

impl VideoCapture {
    pub fn check(&self) -> Result<()> {
        // imagefreeze keeps producing samples even after upstream EOS.
        if let Self::Screen { _capture: capture } = self {
            ensure!(
                capture
                    .reader
                    .as_ref()
                    .is_some_and(|reader| !reader.is_finished()),
                "The capture source ended."
            );
        }
        Ok(())
    }
}

pub fn video(
    pipeline: &gst::Pipeline,
    source: &Source,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<Option<VideoCapture>> {
    let request = match &source.target {
        Target::Window { handle, pid } => json!({
            "action": "video",
            "kind": "window",
            "id": *handle,
            "pid": *pid,
            "width": width,
            "height": height,
            "fps": fps,
        }),
        Target::Monitor(id) => json!({
            "action": "video",
            "kind": "monitor",
            "id": *id,
            "width": width,
            "height": height,
            "fps": fps,
        }),
        Target::Pattern => return Ok(None),
        Target::Camera(input) => {
            let capture =
                crate::sources::camera::macos::Capture::start(pipeline, &source.info, input)?;
            return Ok(Some(VideoCapture::Camera { _capture: capture }));
        }
    };
    let size = width as usize * height as usize * 4;
    let capture = Capture::attach(
        pipeline,
        "capture",
        "video",
        request,
        gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("width", width as i32)
            .field("height", height as i32)
            .field("framerate", gst::Fraction::new(fps as i32, 1))
            .build(),
        size,
        Some(size),
    )?;
    Ok(Some(VideoCapture::Screen { _capture: capture }))
}
pub fn input(source: &Source) -> Result<gst::Element> {
    if matches!(source.target, Target::Pattern) {
        Ok(gst::ElementFactory::make("videotestsrc")
            .property("is-live", true)
            .build()?)
    } else {
        Ok(gst::ElementFactory::make("appsrc")
            .name("capture")
            .build()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_pcm_is_stale_after_retirement_even_when_the_same_client_resumes() {
        gst::init().unwrap();
        let capture = Capture {
            child: Command::new("/usr/bin/true").spawn().unwrap(),
            reader: None,
            audio_inventory: Arc::new(AtomicU64::new((1 << 32) | 1)),
        };
        let mut queued = gst::Buffer::with_size(1920).unwrap();
        queued.make_mut().set_offset(1);
        assert!(capture.accepts_audio(&queued, 1));
        // Mute on format change, then restore the same number of clients.
        capture
            .audio_inventory
            .store((2 << 32) | 0x7fff_ffff, Ordering::Release);
        assert!(!capture.accepts_audio(&queued, 1));
        capture
            .audio_inventory
            .store((3 << 32) | 1, Ordering::Release);
        assert!(!capture.accepts_audio(&queued, 1));
        assert!(!capture.accepts_audio(&queued, 3));
        queued.make_mut().set_offset(3);
        assert!(capture.accepts_audio(&queued, 3));
    }

    #[test]
    fn ended_screen_helper_is_detected_independently_of_frozen_frames() {
        let child = Command::new("/usr/bin/true").spawn().unwrap();
        let reader = std::thread::spawn(|| {});
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !reader.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let capture = VideoCapture::Screen {
            _capture: Capture {
                child,
                reader: Some(reader),
                audio_inventory: Arc::default(),
            },
        };
        assert!(capture.check().is_err());
    }

    #[test]
    fn resolve_helper_selects_outer_bundle_helper_instead_of_self() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("PodeTelar.app/Contents/MacOS/PodeTelar");
        let inner = dir
            .path()
            .join("PodeTelar.app/Contents/Helpers/PodeTelar.app/Contents/MacOS/PodeTelar");
        let fallback = dir.path().join("fallback/PodeTelar");
        std::fs::create_dir_all(outer.parent().unwrap()).unwrap();
        std::fs::create_dir_all(inner.parent().unwrap()).unwrap();
        std::fs::write(&outer, b"outer").unwrap();
        std::fs::write(&inner, b"inner").unwrap();

        assert_eq!(resolve_helper(&inner, &fallback), outer);

        let link = dir.path().join("PodeTelar-link.app");
        std::os::unix::fs::symlink(dir.path().join("PodeTelar.app"), &link).unwrap();
        let linked_inner = link.join("Contents/Helpers/PodeTelar.app/Contents/MacOS/PodeTelar");
        assert!(same_file(&resolve_helper(&linked_inner, &fallback), &outer));
    }

    #[test]
    fn resolve_helper_uses_fallback_outside_app_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("target/release/podetelar-publisher");
        let fallback = dir
            .path()
            .join(".local/macos/PodeTelar.app/Contents/MacOS/PodeTelar");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"dev").unwrap();

        assert_eq!(resolve_helper(&exe, &fallback), fallback);
    }

    #[test]
    fn default_output_uid_queries_coreaudio_cleanly() {
        let uid = default_output_uid_within(std::time::Duration::from_secs(2)).unwrap();
        if let Some(uid) = uid {
            assert!(!uid.is_empty());
        }
    }

    #[test]
    fn bounded_probe_times_out_when_query_stalls() {
        fn stalled() -> Result<Option<String>> {
            std::thread::sleep(std::time::Duration::from_millis(250));
            Ok(Some("late".into()))
        }
        let probe = BoundedProbe::new("podetelar-coreaudio-timeout-test", stalled);
        let started = std::time::Instant::now();
        assert!(probe.query(std::time::Duration::from_millis(40)).is_err());
        assert!(started.elapsed() < std::time::Duration::from_millis(200));
        // A second caller while the first is still stalled also bounds its wait.
        assert!(probe.query(std::time::Duration::from_millis(20)).is_err());
        // Once the stalled call completes, the single worker recovers.
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(
            probe
                .query(std::time::Duration::from_secs(1))
                .unwrap()
                .as_deref(),
            Some("late")
        );
    }
}
