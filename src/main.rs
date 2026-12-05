// The Windows agent runs without a console or a dedicated app window; Restora PWA is the user interface.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod agent;
mod backend;
mod config;
mod escpos;
mod launch;
mod local;
mod logo;
mod printers;
#[cfg(windows)]
mod pwa;
mod slips;
#[cfg(windows)]
mod startup;
mod status;

use std::sync::{Arc, Mutex};

/// Windows has no console to log to, so the log is a file next to the settings.
fn start_logging() {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(config::folder().join("agent.log"));
    match file {
        Ok(file) if cfg!(windows) => tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .init(),
        _ => tracing_subscriber::fmt::init(),
    }
}

#[cfg(windows)]
fn embedded_parent(args: &[String]) -> Result<Option<u32>, &'static str> {
    if !args.iter().any(|argument| argument == "--embedded") {
        return Ok(None);
    }
    let parent = args
        .windows(2)
        .find(|pair| pair[0] == "--parent-pid")
        .and_then(|pair| pair[1].parse::<u32>().ok())
        .filter(|pid| *pid > 0)
        .ok_or("Embedded printing requires a valid --parent-pid")?;
    Ok(Some(parent))
}

/// Stop the silent engine when its owning Electron process exits, including after a crash.
#[cfg(windows)]
fn exit_with_parent(parent_pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_ACCESS_RIGHTS, WaitForSingleObject,
    };
    std::thread::spawn(move || unsafe {
        // PROCESS_SYNCHRONIZE: wait for the real parent handle, not a reusable PID.
        let Ok(handle) = OpenProcess(PROCESS_ACCESS_RIGHTS(0x0010_0000), false, parent_pid) else {
            std::process::exit(0);
        };
        WaitForSingleObject(handle, INFINITE);
        let _ = CloseHandle(handle);
        std::process::exit(0);
    });
}

#[cfg(windows)]
fn launched_at_startup() -> bool {
    if std::env::args().any(|argument| argument == "--background") {
        return true;
    }
    #[cfg(feature = "store")]
    {
        // Packaged desktop apps expose an explicit StartupTask activation kind.
        if let Ok(activation) = windows::ApplicationModel::AppInstance::GetActivatedEventArgs()
            && let Ok(kind) = activation.Kind()
        {
            return kind == windows::ApplicationModel::Activation::ActivationKind::StartupTask;
        }
    }
    false
}

fn main() {
    #[cfg(windows)]
    let args = std::env::args().collect::<Vec<_>>();
    #[cfg(windows)]
    let embedded_pid = match embedded_parent(&args) {
        Ok(pid) => pid,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    start_logging();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "Restora Agent starting"
    );
    std::panic::set_hook(Box::new(|info| tracing::error!("agent panic: {info}")));
    #[cfg(windows)]
    if let Some(parent) = embedded_pid {
        exit_with_parent(parent);
    }
    #[cfg(windows)]
    let interactive = embedded_pid.is_none()
        && !launched_at_startup()
        && !args.iter().any(|arg| arg == "--headless");
    #[cfg(all(windows, not(feature = "store")))]
    if interactive {
        let remove = args.iter().any(|arg| arg == "--remove-managed-pwa");
        let install = args.iter().any(|arg| arg == "--install-managed-pwa");
        if remove && install {
            tracing::error!("Choose only one managed PWA maintenance command");
            std::process::exit(2);
        }
        if remove || install {
            if let Err(error) = managed_pwa::configure(install) {
                tracing::error!("Could not update the Restora managed Edge PWA policy: {error}");
                std::process::exit(1);
            }
            return;
        }
    }

    // The Restora pages allowed to call the agent; RESTORA_ORIGINS (comma separated) replaces them.
    let origins = std::env::var("RESTORA_ORIGINS")
        .unwrap_or_else(|_| "https://app.restora.live,https://dev-app.restora.live,https://restora-live.web.app,https://restora-live.firebaseapp.com,https://restora-live-dev.web.app,https://restora-live-dev.firebaseapp.com,http://localhost:3000".to_string())
        .split(',')
        .map(|o| o.trim().trim_end_matches('/').to_string())
        .filter(|o| !o.is_empty())
        .collect();
    let agent = Arc::new(agent::Agent::new());
    let runtime = tokio::runtime::Runtime::new().expect("the async runtime");

    let listener = match runtime.block_on(tokio::net::TcpListener::bind(local::ADDRESS)) {
        Ok(listener) => listener,
        Err(err) => {
            // The agent is already running: a second launch opens the existing Restora PWA instead of a browser tab.
            tracing::error!("cannot listen on {}: {err}", local::ADDRESS);
            #[cfg(windows)]
            if interactive {
                pwa::open(
                    &local::app_url(),
                    if config::load().is_some() {
                        "/orders"
                    } else {
                        "/settings/printers"
                    },
                );
            }
            #[cfg(not(windows))]
            local::open_setup();
            return;
        }
    };
    tracing::info!("listening on http://{}", local::ADDRESS);
    let paired = agent.paired();
    runtime.spawn(backend::run(agent.clone()));
    runtime.spawn(async move {
        axum::serve(listener, local::router(agent, origins))
            .await
            .unwrap()
    });

    #[cfg(windows)]
    if interactive {
        // Portable builds retain the user's existing Start-with-Windows opt-out. Store builds use StartupTask.
        startup::ensure_autostart();
        #[cfg(not(feature = "store"))]
        if let Err(error) = managed_pwa::ensure_installed() {
            tracing::warn!("Restora managed Edge PWA provisioning skipped: {error}");
        }
        pwa::open(
            &local::app_url(),
            if paired {
                "/orders"
            } else {
                "/settings/printers"
            },
        );
    }
    #[cfg(not(windows))]
    if !paired {
        local::open_setup();
    }

    // The agent is a background printing service. The PWA is the only staff-facing application.
    #[cfg(windows)]
    runtime.block_on(std::future::pending::<()>());

    // Elsewhere (development) the agent runs until it is stopped.
    #[cfg(not(windows))]
    runtime.block_on(tokio::signal::ctrl_c()).ok();
}

#[cfg(all(windows, not(feature = "store")))]
mod managed_pwa;

#[cfg(all(test, windows))]
mod embedded_tests {
    use super::embedded_parent;

    #[test]
    fn embedded_mode_requires_parent_and_standalone_is_unchanged() {
        let args = |parts: &[&str]| {
            parts
                .iter()
                .map(|part| part.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(embedded_parent(&args(&["engine"])), Ok(None));
        assert_eq!(
            embedded_parent(&args(&["engine", "--background"])),
            Ok(None)
        );
        assert_eq!(
            embedded_parent(&args(&["engine", "--embedded"])),
            Err("Embedded printing requires a valid --parent-pid")
        );
        assert_eq!(
            embedded_parent(&args(&["engine", "--embedded", "--parent-pid", "0"])),
            Err("Embedded printing requires a valid --parent-pid")
        );
        assert_eq!(
            embedded_parent(&args(&["engine", "--embedded", "--parent-pid", "123"])),
            Ok(Some(123))
        );
    }
}
