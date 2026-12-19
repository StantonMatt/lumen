use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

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
		std::fs::create_dir(&dir).unwrap();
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
