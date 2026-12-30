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
				match camera.kind.map(kind) {
					Some(kind) => writeln!(out, "  {}  {} ({kind})", camera.id, camera.name).unwrap(),
					None => writeln!(out, "  {}  {}", camera.id, camera.name).unwrap(),
				}
			}
		},
	);

	// One listing, so every window's app and displays are among those printed.
	let desktop = moq_video::capture::desktop().await;
	section(
		&mut out,
		"Displays",
		desktop
			.as_ref()
			.map_err(ToString::to_string)
			.and_then(|desktop| match &desktop.display_error {
				Some(error) => Err(error.clone()),
				None => Ok(desktop.displays.as_slice()),
			}),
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
		desktop.as_ref().map(|desktop| desktop.windows.as_slice()),
		|out, windows| {
			let apps = &desktop.as_ref().expect("windows were listed").apps;
			for window in windows {
				writeln!(out, "  {}  {}", window.id, describe(window, apps)).unwrap();
			}
		},
	);

	// Only apps `--app` can capture: elsewhere an app id would be refused.
	section(
		&mut out,
		"Applications",
		desktop.as_ref().map_err(ToString::to_string).and_then(|desktop| {
			let apps: Vec<_> = desktop.apps.iter().filter(|app| app.source().is_some()).collect();
			match apps.is_empty() && !desktop.apps.is_empty() {
				true => Err("app capture is not supported on this platform; capture a window instead".to_string()),
				false => Ok(apps),
			}
		}),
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

/// What kind of camera, in words.
fn kind(kind: moq_video::capture::CameraKind) -> &'static str {
	use moq_video::capture::CameraKind;
	match kind {
		CameraKind::BuiltIn => "built in",
		CameraKind::External => "external",
		CameraKind::Phone => "phone",
		CameraKind::Virtual => "virtual",
		_ => "other",
	}
}

/// A window as `moq devices` and completions show it: its app's name, title,
/// size, and whether it is minimized.
pub fn describe(window: &moq_video::capture::Window, apps: &[moq_video::capture::App]) -> String {
	let app = apps
		.iter()
		.find(|app| app.id == window.app)
		.map_or(window.app.as_str(), |app| app.name.as_str());
	let title = match window.title.is_empty() {
		true => "(untitled)",
		false => &window.title,
	};
	let minimized = match window.minimized {
		true => ", minimized",
		false => "",
	};
	format!("{app} - {title} ({}x{}{minimized})", window.width, window.height)
}

/// Render one section: its items, the reason it's empty, or why this platform
/// can't list it.
fn section<T, E: std::fmt::Display>(
	out: &mut String,
	title: &str,
	result: Result<impl AsRef<[T]>, E>,
	render: impl FnOnce(&mut String, &[T]),
) {
	writeln!(out, "{title}:").unwrap();
	match result {
		Ok(items) if items.as_ref().is_empty() => writeln!(out, "  (none)").unwrap(),
		Ok(items) => render(out, items.as_ref()),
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
			moq_video::capture::desktop()
				.await
				.expect("list the desktop after WASAPI");
		});
	}
}
