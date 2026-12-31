// Internal host startup helpers report errors as `Result<_, ()>` after logging them.
#![allow(clippy::result_unit_err)]

mod apps;
mod capture;
mod config;
mod enrollment;
mod follow;
mod gpu;
mod grants;
mod input;
mod native;
mod notice;
mod priority;
mod question;
mod session;
mod state;
mod tray;
mod window;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use async_shutdown::ShutdownManager;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::session::manager::Desktop;

const USAGE: &str = "Usage: lumen [--config <path>]   run the host (default config: ~/.config/lumen/config.toml)
       lumen pair                 approve a waiting device from a terminal
       lumen paired               list the paired devices
       lumen unpair [NODE|--all]  revoke one device (only if unique without NODE), or all
       lumen --version            print the version";

/// Reasons for initiating a global shutdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
	/// SIGINT or SIGTERM.
	AppQuit,
}

fn main() -> ExitCode {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let config_path = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
		["pair"] => return enrollment::command(None),
		["unpair"] => return enrollment::command(Some("")),
		["unpair", id] if !id.is_empty() => return enrollment::command(Some(id)),
		["pair", "--approve"] => return enrollment::approve(),
		["paired"] => return enrollment::paired(),
		["--version"] => {
			println!("lumen {}", env!("CARGO_PKG_VERSION"));
			return ExitCode::SUCCESS;
		},
		["restore-sound"] => return u8::from(session::stream::outputs::restore().is_err()).into(),
		["icon", file] => {
			let icon = apps::draw(Path::new(file)).unwrap_or_default();
			let written = std::io::stdout().write_all(&icon);
			return written.map_or(ExitCode::FAILURE, |()| ExitCode::SUCCESS);
		},
		[] => dirs::config_dir().unwrap_or_default().join("lumen/config.toml"),
		["--config", path] => PathBuf::from(path),
		_ => {
			eprintln!("{USAGE}");
			return ExitCode::from(2);
		},
	};

	// Unused Mesa drivers can keep LLVM mapped for the lifetime of the Vulkan instance.
	// NVIDIA also loads EGL during device discovery, even for headless encoding.
	let module = |name| Path::new("/sys/module").join(name).is_dir();
	let nvidia = module("nvidia");
	if std::env::var_os("VK_LOADER_DRIVERS_DISABLE").is_none() {
		let disable = if !nvidia || module("amdgpu") || module("radeon") || module("asahi") {
			"*lvp*"
		} else {
			"*lvp*,*radeon*,*asahi*"
		};
		// SAFETY: no other thread runs yet.
		unsafe { std::env::set_var("VK_LOADER_DRIVERS_DISABLE", disable) };
	}
	let nvidia_egl = Path::new("/usr/share/glvnd/egl_vendor.d/10_nvidia.json");
	if nvidia
		&& nvidia_egl.is_file()
		&& std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_none()
		&& std::env::var_os("__EGL_VENDOR_LIBRARY_DIRS").is_none()
	{
		// SAFETY: no other thread runs yet.
		unsafe { std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", nvidia_egl) };
	}
	tracing_subscriber::fmt()
		.with_env_filter(EnvFilter::try_from_env("LUMEN_LOG").unwrap_or_else(|_| EnvFilter::new("info")))
		.init();
	let mut config = match Config::load(&config_path) {
		Ok(config) => config,
		Err(e) => {
			tracing::error!("Failed to read the configuration: {e}");
			return ExitCode::FAILURE;
		},
	};
	if config.output.is_empty() {
		config.output = match capture::default_output() {
			Ok(name) => name,
			Err(e) => {
				tracing::error!("Could not select a monitor: {e}");
				return ExitCode::FAILURE;
			},
		};
	}
	// Enrollment, QUIC transport and input share this one thread; video runs on threads of its own.
	let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
		Ok(runtime) => runtime,
		Err(e) => {
			tracing::error!("Failed to start the async runtime: {e}");
			return ExitCode::FAILURE;
		},
	};
	match runtime.block_on(run(Arc::new(config))) {
		Ok(()) => ExitCode::SUCCESS,
		Err(()) => ExitCode::FAILURE,
	}
}

async fn run(config: Arc<Config>) -> Result<(), ()> {
	let shutdown = ShutdownManager::new();
	let mut terminate = signal(SignalKind::terminate()).map_err(|e| tracing::error!("Failed to watch SIGTERM: {e}"))?;
	std::thread::spawn(session::stream::outputs::restore);
	native::serve(config, Desktop::default(), shutdown.clone())?;
	tokio::spawn({
		let shutdown = shutdown.clone();
		async move {
			tokio::select! {
				_ = tokio::signal::ctrl_c() => {},
				_ = terminate.recv() => {},
			}
			tracing::info!("Shutting down.");
			let _ = shutdown.trigger_shutdown(ShutdownReason::AppQuit);
		}
	});
	let _ = shutdown.wait_shutdown_triggered().await;
	shutdown.wait_shutdown_complete().await;
	// The runtime waits for its threads. None may be inside the graphics driver when the process ends.
	gpu::cool();
	Ok(())
}
