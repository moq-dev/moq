//! Following Linux cameras as they come and go: V4L2 nodes appearing in and
//! leaving `/dev` (or becoming openable, as udev sets their permissions), and
//! with the `pipewire` feature, camera nodes in PipeWire's registry.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use kio::clock::Instant;

use super::watch::{Pace, Publisher};
use super::{Camera, Watch};
use crate::Error;

/// Follow the cameras.
pub(super) async fn watch() -> Result<Watch<Vec<Camera>>, Error> {
	#[cfg(feature = "pipewire")]
	let access = match super::pipewire::camera::Access::new().await {
		Ok(access) => Some(access),
		Err(error) => {
			let cameras = super::v4l2::cameras()?;
			if cameras.is_empty() {
				return Err(error);
			}
			tracing::warn!(%error, "camera portal unavailable; following the listed V4L2 cameras only");
			None
		}
	};
	let publisher = Arc::new(Publisher::new());
	let (stop, stopped) = UnixStream::pair().map_err(|e| Error::codec(anyhow::anyhow!("camera watch stop: {e}")))?;
	let thread = std::thread::Builder::new()
		.name("moq-cameras".into())
		.spawn({
			let publisher = publisher.clone();
			move || {
				#[cfg(feature = "pipewire")]
				let result = follow(&publisher, &stopped, access);
				#[cfg(not(feature = "pipewire"))]
				let result = follow(&publisher, &stopped);
				if let Err(error) = result {
					publisher.fail(error);
				}
			}
		})
		.map_err(|e| Error::codec(anyhow::anyhow!("start the camera watch: {e}")))?;
	let follower = Follower {
		stop: Some(stop),
		thread: Some(thread),
	};
	Watch::new(&publisher, Box::new(follower)).started().await
}

/// The camera watch's thread, stopped by closing its end of a socket pair and
/// joined on drop.
struct Follower {
	stop: Option<UnixStream>,
	thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Follower {
	fn drop(&mut self) {
		drop(self.stop.take());
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// Run the camera watch until `stop` closes, listing again, paced, after each
/// change `/dev` or PipeWire reports.
fn follow(
	publisher: &Publisher<Vec<Camera>>,
	stop: &UnixStream,
	#[cfg(feature = "pipewire")] access: Option<super::pipewire::camera::Access>,
) -> Result<(), Error> {
	#[cfg(feature = "pipewire")]
	use super::pipewire::camera::{Access, Registry};

	let devices = Devices::watch()?;
	#[cfg(feature = "pipewire")]
	let (mut registry, mut presence) = match access {
		Some(Access::Session) => (Registry::connect(None)?, None),
		Some(Access::Portal(remote)) => (Registry::connect(Some(remote))?, None),
		Some(Access::Absent(presence)) => (None, Some(presence)),
		None => (None, None),
	};
	let mut pace = Pace::default();
	pace.changed();
	loop {
		if pace.due(Instant::now()) {
			#[cfg_attr(
				not(feature = "pipewire"),
				expect(unused_mut, reason = "PipeWire listing mutates the fallback list")
			)]
			let mut cameras = super::v4l2::cameras()?;
			#[cfg(feature = "pipewire")]
			if let Some(current) = &registry {
				cameras = current.cameras(cameras)?;
				// Listing dispatches registry events too, so a device change
				// may already have been drained from the fd.
				if current.changed() {
					pace.changed();
				}
			}
			publisher.publish(cameras);
		}
		let timeout = pace.timeout(Instant::now()).map_or(-1, |wait| {
			// Round up, so a wait never ends just short of the deadline.
			i32::try_from(wait.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
		});
		let poll = |fd: RawFd| libc::pollfd {
			fd,
			events: libc::POLLIN,
			revents: 0,
		};
		#[cfg(feature = "pipewire")]
		let (pipewire, portal) = (
			registry.as_ref().map_or(-1, Registry::fd),
			presence.as_ref().map_or(-1, |presence| presence.fd()),
		);
		#[cfg(not(feature = "pipewire"))]
		let (pipewire, portal) = (-1, -1);
		// poll(2) skips an entry whose fd is negative.
		let mut fds = [
			poll(stop.as_raw_fd()),
			poll(devices.0.as_raw_fd()),
			poll(pipewire),
			poll(portal),
		];
		// SAFETY: `fds` holds as many entries as it says, and outlives the call.
		if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() != std::io::ErrorKind::Interrupted {
				return Err(Error::codec(anyhow::anyhow!("wait for camera changes: {error}")));
			}
			continue;
		}
		if fds[0].revents != 0 {
			return Ok(());
		}
		if fds[1].revents != 0 && devices.changed()? {
			pace.changed();
		}
		#[cfg(feature = "pipewire")]
		if fds[2].revents != 0
			&& let Some(current) = &registry
			&& current.dispatch()?
		{
			pace.changed();
		}
		#[cfg(feature = "pipewire")]
		if fds[3].revents != 0
			&& let Some(follower) = &mut presence
			&& let Some(remote) = follower.poll()?
		{
			presence = None;
			registry = Registry::connect(Some(remote))?;
			pace.changed();
		}
	}
}

/// An inotify watch on `/dev`.
struct Devices(OwnedFd);

impl Devices {
	fn watch() -> Result<Self, Error> {
		let fail = |what: &str| Error::codec(anyhow::anyhow!("{what}: {}", std::io::Error::last_os_error()));
		// SAFETY: takes only flags; the fd it returns is ours.
		let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
		if fd < 0 {
			return Err(fail("watch /dev"));
		}
		// SAFETY: `fd` was just opened and is owned by nothing else.
		let fd = unsafe { OwnedFd::from_raw_fd(fd) };
		// A node udev made openable reports as an attribute change.
		let mask = libc::IN_CREATE | libc::IN_DELETE | libc::IN_ATTRIB | libc::IN_MOVED_FROM | libc::IN_MOVED_TO;
		// SAFETY: the path is a NUL-terminated literal.
		if unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c"/dev".as_ptr(), mask) } < 0 {
			return Err(fail("watch /dev"));
		}
		Ok(Self(fd))
	}

	/// Read what `/dev` reported, returning whether a video node came, went,
	/// or changed.
	fn changed(&self) -> Result<bool, Error> {
		let mut changed = false;
		let mut buffer = [0u8; 4096];
		loop {
			// SAFETY: reads at most the buffer's length into it.
			let read = unsafe { libc::read(self.0.as_raw_fd(), buffer.as_mut_ptr().cast(), buffer.len()) };
			if read < 0 {
				let error = std::io::Error::last_os_error();
				return match error.kind() {
					std::io::ErrorKind::WouldBlock => Ok(changed),
					std::io::ErrorKind::Interrupted => continue,
					_ => Err(Error::codec(anyhow::anyhow!("read /dev changes: {error}"))),
				};
			}
			changed |= names(&buffer[..read as usize]).any(|name| name.starts_with(b"video"));
		}
	}
}

/// The file names in a buffer of inotify events.
fn names(mut events: &[u8]) -> impl Iterator<Item = &[u8]> {
	const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
	std::iter::from_fn(move || {
		if events.len() < HEADER {
			return None;
		}
		// The `len` field follows `wd`, `mask`, and `cookie`, each four bytes.
		let length = u32::from_ne_bytes(events[12..16].try_into().unwrap()) as usize;
		let end = HEADER.checked_add(length)?.min(events.len());
		let name = &events[HEADER..end];
		events = &events[end..];
		// The name is NUL-padded to its slot.
		Some(&name[..name.iter().position(|&byte| byte == 0).unwrap_or(name.len())])
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn event(name: &[u8], slot: usize) -> Vec<u8> {
		let mut event = vec![0u8; 16];
		event[12..16].copy_from_slice(&(slot as u32).to_ne_bytes());
		event.extend_from_slice(name);
		event.resize(16 + slot, 0);
		event
	}

	#[test]
	fn inotify_names_come_out_of_their_padded_slots() {
		let buffer = [event(b"video0", 16), event(b"tty1", 8), event(b"", 0)].concat();
		let listed: Vec<_> = names(&buffer).collect();
		assert_eq!(listed, [&b"video0"[..], b"tty1", b""]);
		// A slot that runs past the buffer ends at it, rather than reading on.
		let mut cut = event(b"video1", 32);
		cut.truncate(20);
		assert_eq!(names(&cut).collect::<Vec<_>>(), [&b"vide"[..]]);
	}
}

#[cfg(test)]
mod vivid {
	use std::time::Duration;

	use super::*;
	use crate::capture::{self, CameraKind, Config};

	fn sudo(command: &str) {
		let status = std::process::Command::new("sudo")
			.args(["-n", "sh", "-c", command])
			.status()
			.expect("run sudo");
		assert!(status.success(), "sudo {command}");
	}

	/// The `vivid` capture camera, found by its driver.
	fn vivid(cameras: &[Camera]) -> Option<&Camera> {
		cameras.iter().find(|camera| {
			kodecs_v4l::Device::with_path(&camera.id)
				.and_then(|device| device.query_caps())
				.is_ok_and(|caps| caps.driver == "vivid")
		})
	}

	/// Wait for a list `check` accepts, failing after ten seconds.
	async fn until(watch: &mut Watch<Vec<Camera>>, what: &str, check: impl Fn(&[Camera]) -> bool) -> Vec<Camera> {
		let deadline = Instant::now().saturating_add(Duration::from_secs(10));
		loop {
			let left = deadline.saturating_duration_since(Instant::now());
			let cameras = kio::clock::timeout(left, watch.next())
				.await
				.unwrap_or_else(|_| panic!("the watch never saw {what}"))
				.unwrap();
			if check(&cameras) {
				return cameras;
			}
		}
	}

	#[tokio::test]
	#[ignore = "needs the vivid kernel module and passwordless sudo to reload it; run with just rs v4l2 (also run nightly)"]
	async fn vivid_reload_wakes_the_watch_and_its_virtual_camera_pictures() {
		kio::clock::host_time();
		let mut watch = Watch::cameras().await.expect("watch cameras");
		let cameras = watch.next().await.unwrap();
		let Some(camera) = vivid(&cameras) else {
			assert!(
				std::env::var_os("CI_STRICT").is_none(),
				"no vivid capture node; load it with `sudo modprobe vivid`"
			);
			eprintln!("skipping: no vivid capture node; load it with `sudo modprobe vivid`");
			return;
		};
		assert_eq!(camera.kind, Some(CameraKind::Virtual));

		let config = Config {
			source: camera.source(),
			width: Some(160),
			height: Some(120),
			framerate: Some(crate::FrameRate::integer(5)),
			..Default::default()
		};
		let mut stream = capture::open(&config).await.expect("open a picture");
		let frame = stream.read().await.unwrap().expect("a picture");
		assert!(matches!(frame.surface, crate::Surface::I420(_)));
		// The device is released before the module goes.
		drop(stream);

		sudo("modprobe -r vivid");
		until(&mut watch, "vivid unload", |cameras| vivid(cameras).is_none()).await;
		// The runner's user is not in the video group, so the nodes become
		// openable, and listed, only once they are its own: the nodes whose
		// driver is vivid, leaving the host's other cameras as they were.
		// SAFETY: takes no arguments.
		let user = unsafe { libc::getuid() };
		sudo(&format!(
			"modprobe vivid && udevadm settle && for node in /sys/class/video4linux/video*; do \
			 if [ \"$(basename \"$(readlink -f \"$node/device/driver\")\")\" = vivid ]; then \
			 chown {user} \"/dev/${{node##*/}}\" || exit 1; fi; done"
		));
		let cameras = until(&mut watch, "vivid load", |cameras| vivid(cameras).is_some()).await;
		assert_eq!(vivid(&cameras).unwrap().kind, Some(CameraKind::Virtual));
	}
}
