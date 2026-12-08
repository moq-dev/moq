//! The system portal's restore token, kept between runs so a screen or window
//! the user already picked reopens without the picker.
//!
//! One token per kind of source, in `$XDG_STATE_HOME/moq/portal/<kind>.token`
//! (`~/.local/state` when unset), holding nothing but the token. Deleting the
//! file brings the picker back. The token is single-use: an open consumes it,
//! and the portal grants a new one, which replaces the file. A grant the user
//! revoked clears it.

use std::path::{Path, PathBuf};

use moq_video::capture::portal::{Kind, RestoreToken, Selection};

/// A portal selection seeded from the token an earlier run stored, and where
/// its replacements go.
pub(crate) struct Grant {
	selection: Selection,
	path: Option<PathBuf>,
}

impl Grant {
	/// Pick `kind` through the portal, restoring the source an earlier run
	/// picked when its token is stored.
	pub(crate) fn new(kind: Kind) -> Self {
		let path = path(kind);
		let selection = match path.as_deref().map(load) {
			Some(Ok(Some(token))) => {
				tracing::info!(?kind, path = %path.as_deref().unwrap_or(Path::new("")).display(), "restoring the source picked earlier; delete the file to pick again");
				Selection::new(kind).with_restore_token(token)
			}
			Some(Ok(None)) | None => Selection::new(kind),
			Some(Err(err)) => {
				tracing::warn!(error = %err, "could not read the stored portal grant; the picker will ask");
				Selection::new(kind)
			}
		};
		Self { selection, path }
	}

	/// The selection to capture, sharing its token with this grant.
	pub(crate) fn selection(&self) -> Selection {
		self.selection.clone()
	}

	/// Store every token the portal grants until `capture` ends, then the last.
	///
	/// A failed write only costs the picker on the next run, so it is logged
	/// rather than ending the capture.
	pub(crate) async fn keep<T>(self, capture: impl Future<Output = T>) -> T {
		let Some(path) = self.path else {
			return capture.await;
		};
		let mut tokens = self.selection.restore_token();
		// The token this run last stored or loaded. Another run may since have
		// replaced the file, so only a change of ours is written.
		let mut kept = tokens.token();
		let watch = async {
			while let Some(token) = tokens.changed().await {
				update(&path, kept.as_ref(), token.as_ref());
				kept = token;
			}
			std::future::pending::<std::convert::Infallible>().await
		};
		let result = tokio::select! {
			result = capture => result,
			never = watch => match never {},
		};
		// The capture may have ended right after a change the watch did not see.
		let last = self.selection.restore_token().token();
		if last != kept {
			update(&path, kept.as_ref(), last.as_ref());
		}
		result
	}
}

/// Store this run's new `token` over its previous one, `kept`. A cleared grant
/// deletes the file only while it still holds `kept`: another run may have
/// stored a grant of its own there since.
fn update(path: &Path, kept: Option<&RestoreToken>, token: Option<&RestoreToken>) {
	if token.is_none() && load(path).ok().flatten().as_ref() != kept {
		return;
	}
	save(path, token);
}

/// Where `kind`'s token lives, or `None` with no home to keep it in.
fn path(kind: Kind) -> Option<PathBuf> {
	let state = std::env::var_os("XDG_STATE_HOME")
		.map(PathBuf::from)
		.filter(|path| path.is_absolute())
		.or_else(|| {
			let home = PathBuf::from(std::env::var_os("HOME")?);
			Some(home.join(".local/state"))
		});
	let Some(state) = state else {
		tracing::warn!("neither XDG_STATE_HOME nor HOME is set, so the portal picker will ask every run");
		return None;
	};
	let name = match kind {
		Kind::Screen => "screen.token",
		Kind::Window => "window.token",
	};
	Some(state.join("moq/portal").join(name))
}

/// The stored token, or `None` when there is none.
fn load(path: &Path) -> std::io::Result<Option<RestoreToken>> {
	match std::fs::read_to_string(path) {
		Ok(token) => {
			let token = token.trim();
			Ok((!token.is_empty()).then(|| RestoreToken::new(token)))
		}
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(err) => Err(err),
	}
}

/// Store `token`, or delete the stored one for `None`, logging a failure.
fn save(path: &Path, token: Option<&RestoreToken>) {
	if let Err(err) = store(path, token) {
		tracing::warn!(error = %err, path = %path.display(), "could not store the portal grant; the picker will ask next run");
	}
}

fn store(path: &Path, token: Option<&RestoreToken>) -> std::io::Result<()> {
	let Some(token) = token else {
		return match std::fs::remove_file(path) {
			Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
			result => result,
		};
	};
	use std::io::Write;
	use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

	let dir = path.parent().unwrap_or(Path::new("."));
	std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
	// Written whole beside the file, then renamed over it, so a reader never sees
	// half a token. Only the user may read it, like any credential, so the
	// temporary file is always a new one we created, never one left in its place.
	let temporary = path.with_extension(format!("token.{}", std::process::id()));
	match std::fs::remove_file(&temporary) {
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
		result => result?,
	}
	let mut file = std::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.mode(0o600)
		.open(&temporary)?;
	let written = file
		.write_all(token.as_str().as_bytes())
		.and_then(|()| file.sync_all())
		.and_then(|()| std::fs::rename(&temporary, path));
	if written.is_err() {
		// Leave no partial credential behind.
		let _ = std::fs::remove_file(&temporary);
	}
	written
}

#[cfg(test)]
mod tests {
	use super::*;

	fn scratch(name: &str) -> PathBuf {
		std::env::temp_dir().join(format!("moq-cli-portal-{name}-{}", std::process::id()))
	}

	#[test]
	fn a_stored_token_reads_back_and_clears() {
		let dir = scratch("roundtrip");
		let path = dir.join("moq/portal/screen.token");
		assert_eq!(load(&path).unwrap(), None);

		store(&path, Some(&RestoreToken::new("abc-123"))).unwrap();
		assert_eq!(load(&path).unwrap(), Some(RestoreToken::new("abc-123")));
		use std::os::unix::fs::PermissionsExt;
		assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

		store(&path, Some(&RestoreToken::new("def-456"))).unwrap();
		assert_eq!(load(&path).unwrap(), Some(RestoreToken::new("def-456")));

		store(&path, None).unwrap();
		assert_eq!(load(&path).unwrap(), None);
		// Clearing what is already gone is fine.
		store(&path, None).unwrap();
		std::fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn a_cleared_grant_keeps_another_runs_token() {
		let dir = scratch("cleared");
		let path = dir.join("window.token");
		let ours = RestoreToken::new("ours");
		let theirs = RestoreToken::new("theirs");
		store(&path, Some(&theirs)).unwrap();
		update(&path, Some(&ours), None);
		assert_eq!(load(&path).unwrap(), Some(theirs.clone()));
		update(&path, Some(&theirs), None);
		assert_eq!(load(&path).unwrap(), None);
		std::fs::remove_dir_all(&dir).unwrap();
	}

	#[test]
	fn an_empty_file_is_no_token() {
		let dir = scratch("empty");
		std::fs::create_dir_all(&dir).unwrap();
		let path = dir.join("window.token");
		std::fs::write(&path, "\n").unwrap();
		assert_eq!(load(&path).unwrap(), None);
		std::fs::remove_dir_all(&dir).unwrap();
	}

	/// The grant seeds the selection with the stored token, and stores what the
	/// selection holds when the capture ends.
	#[tokio::test]
	async fn a_grant_seeds_and_keeps_the_token() {
		let dir = scratch("grant");
		let path = dir.join("screen.token");
		store(&path, Some(&RestoreToken::new("first"))).unwrap();

		let selection = Selection::new(Kind::Screen).with_restore_token(load(&path).unwrap().unwrap());
		let grant = Grant {
			selection: selection.clone(),
			path: Some(path.clone()),
		};
		assert_eq!(
			grant.selection().restore_token().token(),
			Some(RestoreToken::new("first"))
		);

		// A capture during which the portal granted a new token.
		let seen = selection.clone();
		grant
			.keep(async move {
				drop(seen.with_restore_token(RestoreToken::new("second")));
			})
			.await;
		assert_eq!(load(&path).unwrap(), Some(RestoreToken::new("second")));
		std::fs::remove_dir_all(&dir).unwrap();
	}
}
