use crate::capture::{self, CameraKind, Watch};

#[tokio::test]
#[ignore = "requires a Windows camera"]
async fn windows_cameras_report_their_kind_and_the_watch_starts_with_them() {
	kio::clock::host_time();
	let cameras = capture::cameras().await.unwrap();
	assert!(!cameras.is_empty(), "requires a camera");
	for camera in &cameras {
		eprintln!("{}: {:?} ({})", camera.name, camera.kind, camera.id);
		if camera.id.to_ascii_lowercase().starts_with(r"\\?\usb#") {
			assert!(
				matches!(camera.kind, Some(CameraKind::External | CameraKind::BuiltIn)),
				"a USB camera is plugged in or part of the computer: {camera:?}"
			);
		}
	}
	let mut watch = Watch::cameras().await.unwrap();
	assert_eq!(watch.next().await.unwrap(), cameras);
}
