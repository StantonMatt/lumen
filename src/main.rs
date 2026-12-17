// The imported Moonshine code reports errors as `Result<_, ()>` after logging them.
#![allow(clippy::result_unit_err)]

mod capture;
mod clients;
mod clipboard;
mod config;
mod crypto;
mod enrollment;
mod gpu;
mod input;
mod native;
mod pair;
mod rtsp;
mod session;
mod state;
mod tls;
mod webserver;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use async_shutdown::ShutdownManager;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use crate::clients::ClientManager;
use crate::config::Config;
use crate::rtsp::RtspServer;
use crate::session::manager::SessionManager;
use crate::webserver::Webserver;

const USAGE: &str = "Usage: lumen [--config <path>]   run the host (default config: ~/.config/lumen/config.toml)
       lumen pair                 approve a Mac after comparing the codes
       lumen unpair               revoke the paired Mac
       lumen pair <PIN>           give the running host the PIN a pairing client shows";

/// Reasons for initiating a global shutdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
	/// SIGINT or SIGTERM.
	AppQuit,
	HttpShutdown,
	HttpsShutdown,
	RtspShutdown,
}

fn main() -> ExitCode {
	let args: Vec<String> = std::env::args().skip(1).collect();
	let config_path = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
		["pair"] => return enrollment::command(false),
		["unpair"] => return enrollment::command(true),
		["pair", pin] => return pair::send(pin),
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
	// HTTP, RTSP and the control stream share this one thread; video runs on threads of its own.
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
	let state_dir = config::state_dir()?;
	let (cert_path, key_path) = (state_dir.join("cert.pem"), state_dir.join("key.pem"));
	let (cert, key) = tls::load_or_create_certificate(&cert_path, &key_path)?;

	let shutdown = ShutdownManager::new();
	let mut terminate = signal(SignalKind::terminate()).map_err(|e| tracing::error!("Failed to watch SIGTERM: {e}"))?;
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

	let client_manager = ClientManager::new(cert.clone(), key)?;
	let session_manager = SessionManager::new(config.clone(), shutdown.clone());
	let _webserver = Webserver::new(
		config.clone(),
		client_manager.unique_id()?,
		cert,
		(cert_path, key_path),
		client_manager.clone(),
		session_manager.clone(),
		shutdown.clone(),
	)?;
	if let Some(peer) = config.native_peer {
		native::serve(config.clone(), peer, session_manager.desktop.clone(), shutdown.clone())
			.map_err(|e| tracing::error!("Native listener failed: {e}"))?;
	}
	let _rtsp = RtspServer::new(config.clone(), session_manager, shutdown.clone());
	pair::serve(client_manager, shutdown.clone()).map_err(|e| tracing::error!("Failed to listen for PINs: {e}"))?;
	tracing::info!(
		"lumen is ready: add this host by IP in Moonlight (port {}). Streaming output {}.",
		config.port,
		config.output
	);

	let reason = shutdown.wait_shutdown_triggered().await;
	shutdown.wait_shutdown_complete().await;
	if reason == ShutdownReason::AppQuit {
		Ok(())
	} else {
		Err(())
	}
}
