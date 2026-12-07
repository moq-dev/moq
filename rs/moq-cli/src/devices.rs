//! `moq devices`: list what the capture flags can name.
//!
//! Each section prints the identifier `moq import capture` expects in the first
//! column, so the output can be read and pasted straight into `--camera`,
//! `--display`, `--window`, `--app`, `--microphone`, or `--app-audio`.

use std::fmt::Write;

/// Print every capture source this platform can enumerate.
///
/// A source that this platform doesn't implement is reported inline rather than
/// failing the whole listing: a Wayland session with portal-owned selection
/// should still get its cameras.
pub async fn run() -> anyhow::Result<()> {
	let mut out = String::new();

	section(
		&mut out,
		"Cameras",
		moq_video::capture::cameras().await,
		|out, cameras| {
			for camera in cameras {
				writeln!(out, "  {}  {}", camera.id, camera.name).unwrap();
			}
		},
	);

	section(
		&mut out,
		"Displays",
		moq_video::capture::displays().await,
		|out, displays| {
			for display in displays {
				writeln!(
					out,
					"  {}  {} ({}x{})",
					display.id, display.name, display.width, display.height
				)
				.unwrap();
			}
		},
	);

	section(
		&mut out,
		"Windows",
		moq_video::capture::windows().await,
		|out, windows| {
			for window in windows {
				let title = if window.title.is_empty() {
					"(untitled)"
				} else {
					&window.title
				};
				writeln!(
					out,
					"  {}  {} - {} ({}x{})",
					window.id, window.app, title, window.width, window.height
				)
				.unwrap();
			}
		},
	);

	section(
		&mut out,
		"Applications",
		moq_video::capture::apps().await,
		|out, apps| {
			for app in apps {
				writeln!(out, "  {}  {}", app.id, app.name).unwrap();
			}
		},
	);

	section(
		&mut out,
		"Microphones",
		moq_audio::capture::devices().await,
		|out, devices| {
			for device in devices {
				// The default is what `--microphone` picks when omitted, so mark it.
				let marker = if device.default { "*" } else { " " };
				writeln!(out, "  {marker} {}  {}", device.id, device.name).unwrap();
			}
		},
	);

	section(
		&mut out,
		"Audio applications",
		moq_audio::capture::apps().await,
		|out, apps| {
			for app in apps {
				writeln!(out, "  {}  {}", app.id, app.name).unwrap();
			}
		},
	);

	print!("{out}");
	Ok(())
}

/// Render one section: its items, the reason it's empty, or why this platform
/// can't list it.
fn section<T, E: std::fmt::Display>(
	out: &mut String,
	title: &str,
	result: Result<Vec<T>, E>,
	render: impl FnOnce(&mut String, &[T]),
) {
	writeln!(out, "{title}:").unwrap();
	match result {
		Ok(items) if items.is_empty() => writeln!(out, "  (none)").unwrap(),
		Ok(items) => render(out, &items),
		Err(err) => writeln!(out, "  ({err})").unwrap(),
	}
	writeln!(out).unwrap();
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
	#[test]
	fn video_enumeration_after_wasapi() {
		// WASAPI leaves the blocking worker in STA until it exits. Limit the
		// pool to one worker so it cannot hide an apartment conflict by chance.
		let runtime = tokio::runtime::Builder::new_current_thread()
			.max_blocking_threads(1)
			.build()
			.unwrap();
		runtime.block_on(async {
			moq_audio::capture::devices().await.expect("list WASAPI inputs");
			moq_video::capture::cameras().await.expect("list cameras after WASAPI");
			moq_video::capture::displays()
				.await
				.expect("list displays after WASAPI");
			moq_video::capture::windows().await.expect("list windows after WASAPI");
		});
	}
}
