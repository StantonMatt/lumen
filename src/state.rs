use std::collections::HashSet;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StateData {
	unique_id: String,
	#[serde(default)]
	paired_certs: HashSet<String>,
}

impl StateData {
	fn new() -> Self {
		Self {
			unique_id: uuid::Uuid::new_v4().to_string(),
			paired_certs: Default::default(),
		}
	}
}

#[derive(Clone)]
pub struct PersistentState {
	data: Arc<RwLock<StateData>>,
	path: PathBuf,
}

impl PersistentState {
	pub(crate) fn new() -> Result<Self, ()> {
		let path = crate::config::state_dir()?.join("state.toml");

		let data = if path.exists() {
			let serialized =
				std::fs::read_to_string(&path).map_err(|e| tracing::error!("Failed to read state file: {e}"))?;
			let data: StateData = toml::from_str(&serialized)
				.map_err(|e| tracing::error!("Failed to parse state file at '{}': {e}", path.display()))?;

			tracing::debug!("Successfully loaded state from {:?}", path);
			tracing::trace!("State: {data:?}");

			data
		} else {
			StateData::new()
		};

		let state = Self {
			data: Arc::new(RwLock::new(data)),
			path,
		};
		state.save()?;

		Ok(state)
	}

	pub fn get_uuid(&self) -> Result<String, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		Ok(data.unique_id.clone())
	}

	pub(crate) fn save(&self) -> Result<(), ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		let serialized =
			toml::to_string_pretty(&*data).map_err(|e| tracing::warn!("Failed to serialize state: {e}"))?;
		write_private(&self.path, serialized.as_bytes()).map_err(|e| tracing::warn!("Failed to save state file: {e}"))
	}

	pub(crate) fn has_paired_cert(&self, fingerprint: String) -> Result<bool, ()> {
		let data = self
			.data
			.read()
			.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
		Ok(data.paired_certs.contains(&fingerprint))
	}

	pub(crate) fn add_paired_cert(&self, fingerprint: String) -> Result<bool, ()> {
		let inserted = {
			let mut data = self
				.data
				.write()
				.map_err(|poison| tracing::error!("RwLock poisoned: {poison}"))?;
			data.paired_certs.insert(fingerprint)
		};
		if inserted {
			self.save()?;
		} else {
			tracing::warn!("Failed to add paired cert, already exists.");
		}
		Ok(inserted)
	}
}

/// Replace `path` with `contents`, readable only by this user, in its own directory (also only
/// this user's). A crash leaves either the old file or the new one, never part of one.
pub(crate) fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
	let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
	std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
	std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
	let temporary = path.with_extension("tmp");
	// One left by a crash may have another mode.
	let _ = std::fs::remove_file(&temporary);
	let mut file = std::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&temporary)?;
	file.write_all(contents)?;
	file.sync_all()?;
	std::fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn private_files_replace_the_old_one_and_only_this_user_reads_them() {
		let dir = std::env::temp_dir().join(format!("lumen-state-test-{}", std::process::id()));
		let path = dir.join("state.toml");
		write_private(&path, b"old").unwrap();
		write_private(&path, b"new").unwrap();
		assert_eq!(std::fs::read(&path).unwrap(), b"new");
		let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
		assert_eq!((mode(&path), mode(&dir)), (0o600, 0o700));
		assert!(!path.with_extension("tmp").exists());
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
