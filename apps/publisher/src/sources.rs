use serde::Serialize;

#[derive(Clone, Serialize)]
pub struct SourceInfo {
    pub id: String,
    pub label: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub enum Target {
    Monitor(u64),
    #[cfg(not(target_os = "macos"))]
    MonitorDxgi(u64),
    Window {
        handle: u64,
        pid: u32,
    },
    Pattern,
    #[cfg(windows)]
    Camera(camera::Input),
    #[cfg(target_os = "macos")]
    Camera(camera::macos::Input),
}

#[derive(Clone)]
pub struct Source {
    pub info: SourceInfo,
    pub target: Target,
}

impl Source {
    pub fn is_camera(&self) -> bool {
        #[cfg(any(windows, target_os = "macos"))]
        if matches!(self.target, Target::Camera(_)) {
            return true;
        }
        false
    }
}

#[path = "sources/camera.rs"]
pub mod camera;

#[cfg(windows)]
#[path = "sources/windows.rs"]
mod windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Validation {
    Valid,
    Missing,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    TransientError,
}

pub enum Discovery {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Cancelled,
    Available(Vec<Source>),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    PermissionDenied,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Unavailable,
}

pub fn discover_cancellable(cancel: Option<&dyn Fn() -> bool>) -> Discovery {
    #[cfg(target_os = "macos")]
    {
        crate::macos::discover_cancellable(cancel)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = cancel;
        Discovery::Available(enumerate())
    }
}

pub fn enumerate() -> Vec<Source> {
    #[cfg(windows)]
    {
        let sources = windows::enumerate();
        #[cfg(feature = "performance-experiments")]
        let sources = {
            let mut sources = sources;
            if std::env::var("PODETELAR_PERFORMANCE_FIXTURE").is_ok_and(|value| value == "1") {
                sources.push(fixture());
            }
            sources
        };
        sources
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::enumerate()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Vec::new()
    }
}

pub fn validate(source: &Source) -> bool {
    validate_live_cancellable(source, None) == Validation::Valid
}

pub fn validate_live_cancellable(source: &Source, cancel: Option<&dyn Fn() -> bool>) -> Validation {
    #[cfg(windows)]
    {
        let _ = cancel;
        if windows::validate(source) {
            Validation::Valid
        } else {
            Validation::Missing
        }
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::validate_status_cancellable(source, cancel)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = cancel;
        if matches!(source.target, Target::Pattern) {
            Validation::Valid
        } else {
            Validation::Missing
        }
    }
}

pub fn fixture() -> Source {
    Source {
        info: SourceInfo {
            id: "fixture".into(),
            label: "Hardware test pattern".into(),
            width: 1920,
            height: 1080,
        },
        target: Target::Pattern,
    }
}
