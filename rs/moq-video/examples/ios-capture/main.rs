//! Prove iOS capture on a phone: publish the camera, then this app's screen,
//! into a local broadcast, and print once a second what a viewer would get:
//! the publication's status, the frames read back, the rendition's size, and
//! the catalog's rotation.
//!
//! Capture needs an app, with a window for ReplayKit and an Info.plist naming
//! why it wants the camera, so this builds as a static library that the
//! SwiftUI shell beside it calls once it shows. `run.sh` builds the app and
//! launches it on the simulator or a phone.
//!
//! What to check: the camera goes `Live` and frames climb; turning the phone
//! moves the rotation between 0, 90, and 270; sending the app to the
//! background stops the frames, and bringing it back resumes them with the
//! status still `Live`. The screen asks first, then follows the app's
//! orientation when it started, upright, with no rotation, and pauses and
//! resumes the same way.

/// Start the probe on its own thread, once the app shows.
#[cfg(target_os = "ios")]
#[unsafe(no_mangle)]
pub extern "C" fn moq_video_ios_capture_probe() {
	std::thread::spawn(|| {
		let runtime = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("a runtime");
		// Capture holds `!Send` AVFoundation objects, so it runs on a local set.
		let local = tokio::task::LocalSet::new();
		// Exits the app once done, which ends `run.sh`'s console session.
		match local.block_on(&runtime, probe::run()) {
			Ok(()) => {
				println!("probe: done");
				std::process::exit(0);
			}
			Err(err) => {
				println!("probe: failed: {err:#}");
				std::process::exit(1);
			}
		}
	});
}

#[cfg(target_os = "ios")]
mod probe {
	use std::sync::Arc;
	use std::sync::atomic::{AtomicU64, Ordering};
	use std::time::Duration;

	use moq_video::{capture, encode};

	pub async fn run() -> anyhow::Result<()> {
		for camera in capture::cameras().await? {
			println!("probe: camera {} {:?}", camera.id, camera.name);
		}
		println!("probe: the camera for 60s; turn the phone, then background the app and return");
		// The simulator has no camera, so carry on to the screen either way.
		if let Err(err) = publish(capture::Source::Camera(None), Duration::from_secs(60)).await {
			println!("probe: camera failed: {err:#}");
		}
		println!("probe: this app's screen for 30s; allow the prompt, then background the app and return");
		publish(
			capture::Source::Display(capture::DisplaySelection::default()),
			Duration::from_secs(30),
		)
		.await
	}

	/// Publish `source` for `span`, printing what a viewer gets once a second.
	async fn publish(source: capture::Source, span: Duration) -> anyhow::Result<()> {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default())?;
		let mut config = moq_video::capture::Config::default();
		config.source = source;
		let options = encode::Capture::new(config);
		let (publication, driver) = encode::publish_capture(broadcast.clone(), catalog.clone(), options)?;
		let frames = Arc::new(AtomicU64::new(0));
		tokio::select! {
			result = driver.run() => result?,
			result = read(&catalog, &consumer, frames.clone()) => result?,
			() = report(&publication, &catalog, &frames) => {}
			() = kio::clock::sleep(span) => {}
		}
		Ok(())
	}

	/// Count the frames of the catalog's video rendition once it publishes.
	async fn read(
		catalog: &moq_mux::catalog::Producer,
		consumer: &moq_net::broadcast::Consumer,
		frames: Arc<AtomicU64>,
	) -> anyhow::Result<()> {
		let (name, rendition) = loop {
			if let Some((name, rendition)) = catalog.snapshot().video.renditions.into_iter().next() {
				break (name, rendition);
			}
			kio::clock::sleep(Duration::from_millis(100)).await;
		};
		let container = moq_mux::catalog::hang::Wire::try_from(&rendition)?;
		let track = consumer
			.track(&name)?
			.subscribe(moq_net::track::Subscription::default())
			.await?;
		let mut track = moq_mux::container::Consumer::new(track, container);
		while let Some(read) = track.read().await? {
			if let moq_mux::container::Read::Frame { .. } = read {
				frames.fetch_add(1, Ordering::Relaxed);
			}
		}
		Ok(())
	}

	/// Print the status, frames, size, and rotation once a second.
	async fn report(publication: &encode::Publication, catalog: &moq_mux::catalog::Producer, frames: &AtomicU64) {
		let mut tick = kio::clock::interval(Duration::from_secs(1));
		loop {
			tick.tick().await;
			let snapshot = catalog.snapshot();
			let size = snapshot
				.video
				.renditions
				.values()
				.next()
				.map(|rendition| (rendition.coded_width, rendition.coded_height));
			println!(
				"probe: {:?}, {} frames, size {size:?}, rotation {:?}",
				publication.state().status(),
				frames.load(Ordering::Relaxed),
				snapshot.video.rotation,
			);
		}
	}
}
