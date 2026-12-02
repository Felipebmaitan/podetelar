#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
use anyhow::{Context, Result, ensure};
use podetelar_portable::Bundle;
use std::path::PathBuf;

fn run() -> Result<i32> {
    ensure!(cfg!(windows), "The portable publisher requires Windows.");
    let executable = std::env::current_exe()?;
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(windows)]
    if args.first().is_some_and(|arg| arg == "--stage-install") {
        ensure!(
            args.len() == 2,
            "Usage: PodeTelar.exe --stage-install <absolute staging directory>"
        );
        Bundle::read(&executable)?.stage_installed(&PathBuf::from(&args[1]))?;
        return Ok(0);
    }
    #[cfg(windows)]
    podetelar_portable::browser_links::cleanup_legacy()?;
    #[cfg(windows)]
    let installed = podetelar_portable::installed_runtime(&executable)?;
    #[cfg(not(windows))]
    let installed: Option<PathBuf> = None;
    let bundle = installed
        .is_none()
        .then(|| Bundle::read(&executable))
        .transpose()?;
    if args.first().is_some_and(|arg| arg == "--extract") {
        ensure!(
            args.len() == 2,
            "Usage: PodeTelar.exe --extract <new absolute folder>"
        );
        bundle
            .context("Use the standalone portable executable for extraction.")?
            .extract_new(&PathBuf::from(&args[1]))?;
        return Ok(0);
    }
    #[cfg(windows)]
    if args
        .first()
        .is_some_and(|arg| arg == "--enable-browser-links" || arg == "--disable-browser-links")
    {
        ensure!(args.len() == 1, "Invalid browser-link settings request.");
        let bundle = bundle.context("Setup manages browser links for installed builds.")?;
        if args[0] == "--enable-browser-links" {
            podetelar_portable::browser_links::enable(&executable, &bundle.id)?;
        } else {
            podetelar_portable::browser_links::disable()?;
        }
        return Ok(0);
    }
    if args.first().is_some_and(|arg| arg == "--browser-link") {
        ensure!(
            args.len() == 2 && args[1].to_string_lossy().len() <= 4096,
            "Invalid browser invitation."
        );
    }
    let directory = if let Some(bundle) = bundle {
        let base = PathBuf::from(
            std::env::var_os("LOCALAPPDATA").context("Local AppData is unavailable.")?,
        )
        .join("PodeTelarPortable");
        bundle.prepare(&base)?
    } else {
        installed.context("Missing installed runtime.")?
    };
    if args.first().is_some_and(|arg| arg == "--licenses") {
        ensure!(args.len() == 1, "Usage: PodeTelar.exe --licenses");
        #[cfg(windows)]
        std::process::Command::new(
            PathBuf::from(std::env::var_os("WINDIR").context("Windows directory is unavailable.")?)
                .join("explorer.exe"),
        )
        .arg(directory.join("notices"))
        .spawn()?;
        return Ok(0);
    }
    let bundled_probe = args.first().is_some_and(|arg| arg == "--bundled-probe");
    let mut command = podetelar_portable::command(&directory)?;
    #[cfg(windows)]
    command.env(
        "PODETELAR_BROWSER_LINKS",
        if (std::env::var_os("PODETELAR_INSTALLED_EXE").is_some()
            && std::env::var("PODETELAR_INSTALLED_LINKS").as_deref() == Ok("1"))
            || podetelar_portable::browser_links::enabled()
        {
            "1"
        } else {
            "0"
        },
    );
    if bundled_probe {
        ensure!(args.len() == 1, "Usage: PodeTelar.exe --bundled-probe");
        command.arg("--probe");
    } else {
        command.args(args);
    }
    Ok(
        podetelar_portable::run_publisher(&mut command, bundled_probe)?
            .code()
            .unwrap_or(1),
    )
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("PodeTelar: {error:#}");
            if std::env::args_os().len() == 1 {
                #[cfg(windows)]
                unsafe {
                    let text: Vec<u16> = format!("PodeTelar could not start.\n\n{error:#}\n\nDownload a fresh copy or check the runtime cache in Local AppData.")
                        .encode_utf16().chain(Some(0)).collect();
                    windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                        std::ptr::null_mut(),
                        text.as_ptr(),
                        windows_sys::w!("PodeTelar"),
                        0x10,
                    );
                }
            }
            std::process::exit(1);
        }
    }
}
