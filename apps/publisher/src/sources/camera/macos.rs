use super::{Info, Settings, validate_settings};
use crate::sources::{Source, SourceInfo, Target};
use anyhow::{Context, Result, ensure};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSrc;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    ffi::{CStr, CString, c_char, c_void},
    ptr::NonNull,
    time::Duration,
};
use tokio::sync::oneshot;

unsafe extern "C" {
    fn podetelar_camera_permission(
        context: *mut c_void,
        complete: extern "C" fn(*mut c_void, bool),
    );
    fn podetelar_camera_devices() -> *mut c_char;
    fn free(pointer: *mut c_void);
    fn podetelar_camera_start(
        id: *const c_char,
        width: u32,
        height: u32,
        fps: f64,
        context: *mut c_void,
        frame: extern "C" fn(*mut c_void, *const u8, usize),
    ) -> *mut c_void;
    fn podetelar_camera_stop(handle: *mut c_void);
}

pub(super) async fn request_access() -> Result<()> {
    extern "C" fn complete(context: *mut c_void, granted: bool) {
        // AVFoundation calls this once. It can outlive the requesting operation.
        let sender = unsafe { Box::from_raw(context.cast::<oneshot::Sender<bool>>()) };
        let _ = sender.send(granted);
    }
    let (sender, receiver) = oneshot::channel::<bool>();
    unsafe { podetelar_camera_permission(Box::into_raw(Box::new(sender)).cast(), complete) };
    ensure!(
        tokio::time::timeout(Duration::from_secs(30), receiver)
            .await
            .is_ok_and(|result| result == Ok(true)),
        "Allow PodeTelar to access your camera in System Settings → Privacy & Security → Camera, then try again."
    );
    Ok(())
}

#[derive(Clone, Deserialize)]
pub(super) struct Device {
    id: String,
    name: String,
    preferred: bool,
    formats: Vec<Format>,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Format {
    width: u32,
    height: u32,
    min_fps: f64,
    max_fps: f64,
}

pub(super) fn enumerate() -> Vec<super::Device> {
    let Some(json) = NonNull::new(unsafe { podetelar_camera_devices() }) else {
        return Vec::new();
    };
    // The bridge returns an owned NUL-terminated copy.
    let devices = unsafe {
        let devices =
            serde_json::from_slice::<Vec<Device>>(CStr::from_ptr(json.as_ptr()).to_bytes());
        free(json.as_ptr().cast());
        devices
    };
    let mut devices = devices.unwrap_or_default();
    devices.sort_by_cached_key(|device| {
        (
            !device.preferred,
            device.name.to_lowercase(),
            device.id.clone(),
        )
    });
    devices
        .into_iter()
        .filter(|device| !device.id.is_empty() && !device.formats.is_empty())
        .map(|device| super::Device {
            info: Info {
                id: format!("{:x}", Sha256::digest(&device.id)),
                name: device.name.clone(),
            },
            device,
        })
        .collect()
}

#[derive(Clone)]
pub struct Input {
    id: CString,
    fps: f64,
}

impl Device {
    pub(super) fn source(&self, selected: &Info, quality: Settings) -> Result<Source> {
        validate_settings(quality)?;
        let requested_fps = f64::from(quality.fps);
        let (_, fps, info) = self
            .formats
            .iter()
            .filter_map(|format| {
                // Treat fractional NTSC rates such as 29.97 as the nearest UI rate.
                if format.min_fps <= 0.0 || format.max_fps < format.min_fps
                    || format.max_fps + 0.06 < requested_fps
                {
                    return None;
                }
                let fps = requested_fps.clamp(format.min_fps, format.max_fps);
                let info = SourceInfo {
                    id: selected.id.clone(),
                    label: selected.name.clone(),
                    width: format.width,
                    height: format.height,
                };
                let (width, height) = quality.resolution.dimensions(&info).ok()?;
                let output = u64::from(width) * u64::from(height);
                let input = u64::from(info.width) * u64::from(info.height);
                Some(((Reverse(output), input), fps, info))
            })
            .min_by(|(rank, fps, _), (other_rank, other_fps, _)| {
                rank.cmp(other_rank).then_with(|| fps.total_cmp(other_fps))
            })
            .context("This camera does not offer the selected resolution and frame rate. Choose another mode or refresh cameras.")?;
        Ok(Source {
            target: Target::Camera(Input {
                id: CString::new(self.id.as_str())?,
                fps,
            }),
            info,
        })
    }
}

struct Sink {
    source: AppSrc,
    row_bytes: usize,
    rows: usize,
}

extern "C" fn push_frame(context: *mut c_void, data: *const u8, stride: usize) {
    // The bridge holds a locked BGRA pixel buffer through the callback and drains
    // its serial delegate queue before Rust frees the sink.
    let sink = unsafe { &*context.cast::<Sink>() };
    if stride < sink.row_bytes {
        return;
    }
    let mut frame = Vec::with_capacity(sink.rows * sink.row_bytes);
    for row in 0..sink.rows {
        let bytes = unsafe { std::slice::from_raw_parts(data.add(row * stride), sink.row_bytes) };
        frame.extend_from_slice(bytes);
    }
    let _ = sink.source.push_buffer(gst::Buffer::from_mut_slice(frame));
}

pub(crate) struct Capture {
    handle: NonNull<c_void>,
    sink: *mut Sink,
}

// The ObjC session has one Rust owner and its video delegate uses a serial queue.
// Moving the owner between workers is safe. Drop waits for that queue to drain.
unsafe impl Send for Capture {}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            podetelar_camera_stop(self.handle.as_ptr());
            drop(Box::from_raw(self.sink));
        }
    }
}

impl Capture {
    pub(crate) fn start(
        pipeline: &gst::Pipeline,
        info: &SourceInfo,
        input: &Input,
    ) -> Result<Self> {
        let source = pipeline
            .by_name("capture")
            .context("Missing macOS camera input.")?
            .downcast::<AppSrc>()
            .map_err(|_| anyhow::anyhow!("Invalid macOS camera input."))?;
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("width", i32::try_from(info.width)?)
            .field("height", i32::try_from(info.height)?)
            .field(
                "framerate",
                gst::Fraction::approximate_f64(input.fps).context("Invalid camera frame rate.")?,
            )
            .build();
        crate::macos::configure_appsrc(&source, &caps);
        let sink = Box::into_raw(Box::new(Sink {
            source,
            row_bytes: info.width as usize * 4,
            rows: info.height as usize,
        }));
        let handle = unsafe {
            podetelar_camera_start(
                input.id.as_ptr(),
                info.width,
                info.height,
                input.fps,
                sink.cast(),
                push_frame,
            )
        };
        let Some(handle) = NonNull::new(handle) else {
            // A failed start has not installed a video delegate.
            unsafe { drop(Box::from_raw(sink)) };
            anyhow::bail!("Could not open the selected camera.");
        };
        Ok(Self { handle, sink })
    }
}
