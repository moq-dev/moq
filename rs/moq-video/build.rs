fn main() {
	println!("cargo::rerun-if-changed=build.rs");
	cfg_aliases::cfg_aliases! {
		apple: { any(target_os = "macos", target_os = "ios") },
		// Either backend family exposes the same capture and publishing API.
		capture: { any(feature = "capture-camera", feature = "capture-screen") },
		apple_camera: { all(apple, feature = "capture-camera") },
		linux_camera: { all(target_os = "linux", feature = "capture-camera") },
		windows_camera: { all(target_os = "windows", feature = "capture-camera") },
		macos_screen: { all(target_os = "macos", feature = "capture-screen") },
		ios_screen: { all(target_os = "ios", feature = "capture-screen") },
		apple_capture: { any(apple_camera, macos_screen, ios_screen) },
		linux_screen: { all(target_os = "linux", feature = "capture-screen") },
		windows_screen: { all(target_os = "windows", feature = "capture-screen") },
		desktop_screen: { any(macos_screen, linux_screen, windows_screen) },
		// Every watch that lists again on a change event. AVFoundation lists on each notification, unpaced.
		paced_watch: { any(desktop_screen, linux_camera, windows_camera) },
		// X11 polls for frames. The other screen backends repeat a still picture.
		repeating_screen: { any(macos_screen, ios_screen, windows_screen, all(target_os = "linux", feature = "pipewire")) },
		// The Linux backends that name the GPU they open, so its sessions can be counted.
		gpu: { all(target_os = "linux", any(feature = "nvidia", feature = "vaapi", feature = "vulkan-video")) },
	}
}
