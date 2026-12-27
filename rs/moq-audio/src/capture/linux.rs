//! Linux applications as per-application audio names them, from `/proc` and
//! Flatpak's instance records.
//!
//! The PipeWire backend reads these through the client that owns each playback
//! stream. They need no PipeWire, so their tests run without the `pipewire`
//! feature.

use std::path::{Path, PathBuf};

use crate::Error;

/// Who opened a PipeWire client, read from its properties.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Owner {
	/// A Flatpak app, by its app id. Its process ids are the sandbox's own, so
	/// the host's process tree says nothing about it.
	Flatpak(String),
	/// An unsandboxed process.
	Process(u32),
}

impl Owner {
	/// Read the owner from a client's properties, or `None` when they don't say.
	///
	/// A native client is named by `pipewire.sec.pid`, which the server reads
	/// from the socket, since the pid a client reports itself may come from
	/// another pid namespace. A PulseAudio client reaches PipeWire through
	/// `pipewire-pulse`, so its `pipewire.sec.pid` is that server's, and only
	/// `application.process.id`, which the client reports itself, names it.
	pub(super) fn from_props<'a>(prop: impl Fn(&str) -> Option<&'a str>) -> Option<Self> {
		if let Some(app) = prop("pipewire.access.portal.app_id") {
			return Some(Self::Flatpak(app.to_string()));
		}
		// A sandbox without a portal app id reports pids no host process has.
		if prop("pipewire.access") == Some("flatpak") {
			return None;
		}
		let pid = match prop("client.api") {
			Some("pipewire-pulse") => prop("application.process.id")?,
			_ => prop("pipewire.sec.pid")?,
		};
		pid.parse().ok().filter(|&pid| pid > 0).map(Self::Process)
	}

	/// The application's identity, the same after it restarts: a Flatpak's app
	/// id, otherwise the executable's path. `None` once the process is gone or
	/// is not ours to inspect.
	pub(super) fn identity(&self) -> Option<String> {
		match self {
			Self::Flatpak(app) => Some(app.clone()),
			Self::Process(pid) => executable(*pid),
		}
	}

	/// Whether this owner is this process.
	pub(super) fn is_us(&self) -> bool {
		matches!(self, Self::Process(pid) if *pid == std::process::id())
	}
}

/// The recorder in the daemon's PID namespace. Flatpak remounts /proc,
/// so inside it we can compare server credentials and app IDs but cannot
/// walk host process trees.
pub(super) struct Recorder {
	peer: u32,
	flatpak: Option<String>,
	snap: Option<String>,
	/// Only host processes can use the PIDs in Flatpak's instance records.
	instances: Option<PathBuf>,
}

impl Recorder {
	pub(super) fn new(peer: u32) -> Self {
		let flatpak = std::fs::read_to_string("/.flatpak-info")
			.ok()
			.and_then(|info| flatpak_app(&info).map(str::to_owned));
		// pipewire-pulse takes the Snap instance from the AppArmor label
		// snap.<instance>.<command> (module-protocol-pulse/snap-policy.c).
		let snap = std::fs::read_to_string("/proc/self/attr/apparmor/current")
			.or_else(|_| std::fs::read_to_string("/proc/self/attr/current"))
			.ok()
			.and_then(|label| snap_instance(&label).map(str::to_owned))
			.or_else(|| std::env::var("SNAP_INSTANCE_NAME").ok())
			.or_else(|| std::env::var("SNAP_NAME").ok());
		let instances = if peer == std::process::id() && flatpak.is_none() {
			flatpak_dir().ok()
		} else {
			None
		};
		Self {
			peer,
			flatpak,
			snap,
			instances,
		}
	}

	/// True for other applications, false for us. A missing identity is a
	/// separate outcome: never infer "another app" from "not known to be us".
	pub(super) fn includes<'a>(&self, prop: impl Fn(&str) -> Option<&'a str>) -> Result<bool, &'static str> {
		let peer = pid(prop("pipewire.sec.pid")).ok_or("missing PipeWire peer PID")?;
		if peer == self.peer {
			return Ok(false);
		}

		let pulse = prop("client.api") == Some("pipewire-pulse") || prop("pulse.server.type").is_some();
		if pulse && prop("pulse.server.type") != Some("unix") {
			return Err("no local Pulse socket");
		}

		// On a local socket pipewire-pulse reads Flatpak and Snap IDs from
		// the peer, then merges the client's properties. As with the PID
		// below, assume our own clients leave that identity intact.
		let app = prop("pipewire.access.portal.app_id").filter(|id| !id.is_empty());
		let flatpak =
			app.is_some() || prop("pipewire.access") == Some("flatpak") || prop("pipewire.sec.flatpak") == Some("true");
		if let Some(ours) = &self.flatpak
			&& flatpak
		{
			return Ok(app.ok_or("missing Flatpak app ID")? != ours);
		}
		if pulse {
			if let Some(snap) = prop("pipewire.snap.id") {
				// snap-policy.c uses "unknown" if the label lookup fails.
				if matches!(snap, "" | "unknown") {
					return Err("missing Snap instance name");
				}
				return Ok(self.snap.as_deref() != Some(snap));
			}
			if flatpak {
				// Never interpret a sandbox PID in the host namespace.
				// Newer servers also give us the exact Flatpak instance.
				// Without its host record we hear even an app we launched.
				let ancestry = self
					.instances
					.as_ref()
					.zip(prop("pipewire.access.portal.instance_id"))
					.and_then(|(dir, instance)| flatpak_instance_pid(dir, instance))
					.and_then(|pid| outside_tree(pid, self.peer, parent));
				return Ok(ancestry != Some(false));
			}
		}
		if self.flatpak.is_some() {
			if pulse {
				return Err("cannot inspect unsandboxed Pulse clients from inside Flatpak");
			}
			// Direct connections from our sandbox have its app ID. A host
			// process's server PID can coincide with our sandbox-local PID.
			return Ok(true);
		}
		if self.peer != std::process::id() {
			return Err("PipeWire and the recorder use different PID namespaces");
		}

		// Native PipeWire (including pipewire-alsa) already gives us the
		// host PID, even for sandboxes. Ignore their namespace-local PID.
		let owner = if pulse {
			let reported = pid(prop("application.process.id")).ok_or("missing Pulse application PID")?;
			if reported == peer {
				return Err("Pulse reports only the proxy PID");
			}
			if reported == self.peer {
				return Ok(false);
			}
			let path = executable(reported).ok_or("cannot inspect Pulse application")?;
			if let Some(binary) = prop("application.process.binary") {
				// libpulse can read the same kernel suffix as executable().
				let binary = binary.strip_suffix(" (deleted)").unwrap_or(binary);
				if Path::new(&path).file_name().and_then(|name| name.to_str()) != Some(binary) {
					return Err("Pulse PID and executable disagree");
				}
			}
			reported
		} else {
			peer
		};
		outside_tree(owner, self.peer, parent).ok_or("cannot verify playback process ancestry")
	}
}

fn snap_instance(label: &str) -> Option<&str> {
	let (instance, _) = label.strip_prefix("snap.")?.split_once('.')?;
	(!instance.is_empty()).then_some(instance)
}

fn pid(value: Option<&str>) -> Option<u32> {
	value?.parse().ok().filter(|&pid| pid > 0)
}

/// Only reaching init proves the process is outside our tree. An exit,
/// /proc permission error or overlong chain is inconclusive.
fn outside_tree(mut pid: u32, us: u32, parent: impl Fn(u32) -> Option<u32>) -> Option<bool> {
	for _ in 0..MAX_DEPTH {
		if pid == us {
			return Some(false);
		}
		if pid == 1 {
			return Some(true);
		}
		pid = parent(pid).filter(|&next| next != 0 && next != pid)?;
	}
	None
}

/// A human-readable name for application `id`: the last part of a Flatpak app
/// id, or the executable's file stem.
pub(super) fn name(id: &str) -> String {
	match flatpak(id) {
		true => id.rsplit('.').next().unwrap_or(id).to_string(),
		false => Path::new(id)
			.file_stem()
			.map_or_else(|| id.to_string(), |stem| stem.to_string_lossy().into_owned()),
	}
}

/// Executable paths are absolute, and a Flatpak app id never starts with `/`.
fn flatpak(id: &str) -> bool {
	!id.starts_with('/')
}

/// Every running copy of one application, as [`Source::App`](super::Source::App)
/// names it: a Flatpak app id, or an executable's path. Separate copies are not
/// told apart, so a capture mixes them all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Application {
	/// Every sandbox of a Flatpak app, including those it starts itself.
	Flatpak(String),
	/// Every process running an executable, each with what it started.
	Executable(String),
}

impl Application {
	pub(super) fn new(id: &str) -> Self {
		match flatpak(id) {
			true => Self::Flatpak(id.to_string()),
			false => Self::Executable(id.to_string()),
		}
	}

	/// Whether a client opened by `owner` belongs to the application: the same
	/// Flatpak app, or a process that runs the executable or descends from one
	/// that does.
	pub(super) fn owns(&self, owner: &Owner) -> bool {
		match (self, owner) {
			(Self::Flatpak(app), Owner::Flatpak(other)) => app == other,
			(Self::Executable(path), Owner::Process(pid)) => runs_under(*pid, path),
			_ => false,
		}
	}

	/// The host processes whose exit ends the application once none remain:
	/// each Flatpak sandbox, or each process running the executable. Empty when
	/// it is not running.
	pub(super) fn processes(&self) -> Result<Vec<u32>, Error> {
		Ok(match self {
			Self::Flatpak(app) => flatpak_sandboxes(&flatpak_dir()?, app),
			Self::Executable(path) => processes(path),
		})
	}

	/// Whether `pid` is still one of [`processes`](Self::processes), checked
	/// after opening a handle to it in case it exited or the id was reused.
	pub(super) fn runs(&self, pid: u32) -> bool {
		match self {
			Self::Flatpak(_) => alive(pid),
			// A zombie's executable no longer resolves.
			Self::Executable(path) => executable(pid).as_deref() == Some(path.as_str()),
		}
	}
}

/// The processes running `executable` that this process can inspect.
fn processes(executable: &str) -> Vec<u32> {
	let Ok(entries) = std::fs::read_dir("/proc") else {
		return Vec::new();
	};
	let mut pids: Vec<u32> = entries
		.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
		.filter(|&pid| self::executable(pid).as_deref() == Some(executable))
		.collect();
	pids.sort_unstable();
	pids
}

/// The executable's path, or `None` once the process is gone or is not ours to
/// inspect. A binary replaced on disk while running keeps its path.
fn executable(pid: u32) -> Option<String> {
	let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
	let path = path.to_str()?;
	Some(path.strip_suffix(" (deleted)").unwrap_or(path).to_string())
}

/// The state and parent pid of a process, from `/proc/<pid>/stat`.
fn stat(pid: u32) -> Option<(char, u32)> {
	stat_fields(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The state and parent pid from a `/proc/<pid>/stat` line.
fn stat_fields(stat: &str) -> Option<(char, u32)> {
	// The command name is parenthesized and may itself hold spaces and parens,
	// so the fields start after the last `)`: the state, then the parent.
	let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
	let state = fields.next()?.chars().next()?;
	let parent = fields.next()?.parse().ok()?;
	Some((state, parent))
}

/// The parent of a running process.
fn parent(pid: u32) -> Option<u32> {
	stat(pid).map(|(_, parent)| parent)
}

/// Whether `pid` runs: a zombie has exited and is only waiting to be reaped,
/// and its pidfd is already readable.
fn alive(pid: u32) -> bool {
	stat(pid).is_some_and(|(state, _)| state != 'Z')
}

/// Deeper than any real process tree, so a corrupt chain cannot loop.
const MAX_DEPTH: usize = 1024;

/// Whether `pid`, or a process it descends from, runs `executable`. Stops at
/// init, which starts everything.
fn runs_under(pid: u32, executable: &str) -> bool {
	let mut current = pid;
	for _ in 0..MAX_DEPTH {
		if current <= 1 {
			return false;
		}
		if self::executable(current).as_deref() == Some(executable) {
			return true;
		}
		match parent(current) {
			Some(parent) if parent != current => current = parent,
			_ => return false,
		}
	}
	false
}

/// Where Flatpak records its running instances: one directory per instance,
/// named by its instance id, holding the app's `info` and the sandbox's `pid`.
fn flatpak_dir() -> Result<PathBuf, Error> {
	let runtime = std::env::var_os("XDG_RUNTIME_DIR")
		.ok_or_else(|| Error::Device("XDG_RUNTIME_DIR is not set, so Flatpak apps cannot be found".into()))?;
	Ok(PathBuf::from(runtime).join(".flatpak"))
}

/// One instance, without scanning every sandbox for each new client.
/// The client can supply the key. Only read a numeric instance's PID file.
fn flatpak_instance_pid(dir: &Path, instance: &str) -> Option<u32> {
	if instance.is_empty() || !instance.bytes().all(|b| b.is_ascii_digit()) {
		return None;
	}
	let path = dir.join(instance).join("pid");
	let meta = path.symlink_metadata().ok()?;
	// At most a decimal u32 and its newline.
	if !meta.is_file() || meta.len() > u64::from(u32::MAX.ilog10() + 2) {
		return None;
	}
	pid(Some(std::fs::read_to_string(path).ok()?.trim()))
}

/// The host pids of the live sandboxes of Flatpak app `app` recorded under
/// `dir`. An app that starts sandboxes of its own, such as a Chromium-based one,
/// has a record for each.
fn flatpak_sandboxes(dir: &Path, app: &str) -> Vec<u32> {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return Vec::new();
	};
	let mut pids: Vec<u32> = entries
		.filter_map(|entry| {
			let entry = entry.ok()?;
			// `<instance>-private` holds the sandbox's own runtime files.
			if !entry.file_name().to_str()?.bytes().all(|byte| byte.is_ascii_digit()) {
				return None;
			}
			let info = std::fs::read_to_string(entry.path().join("info")).ok()?;
			if flatpak_app(&info)? != app {
				return None;
			}
			let pid: u32 = std::fs::read_to_string(entry.path().join("pid"))
				.ok()?
				.trim()
				.parse()
				.ok()?;
			// Flatpak leaves the record of an instance that has exited.
			alive(pid).then_some(pid)
		})
		.collect();
	pids.sort_unstable();
	pids
}

/// The app id in a Flatpak instance's `info` keyfile: `name` in `[Application]`.
fn flatpak_app(info: &str) -> Option<&str> {
	let mut section = "";
	for line in info.lines().map(str::trim) {
		if let Some(name) = line.strip_prefix('[').and_then(|line| line.strip_suffix(']')) {
			section = name;
		} else if section == "Application"
			&& let Some(("name", value)) = line.split_once('=').map(|(key, value)| (key.trim(), value.trim()))
		{
			return Some(value);
		}
	}
	None
}

/// Which side of a stereo capture a source channel feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
	Left,
	Right,
	Both,
}

/// The stereo side a source port's `audio.channel` feeds, or `None` for one
/// with no place in a stereo mix, such as the LFE or an unpositioned aux.
pub(super) fn side(channel: &str) -> Option<Side> {
	match channel {
		"FL" | "SL" | "RL" | "FLC" | "RLC" | "TFL" | "TRL" | "TSL" | "FLW" => Some(Side::Left),
		"FR" | "SR" | "RR" | "FRC" | "RRC" | "TFR" | "TRR" | "TSR" | "FRW" => Some(Side::Right),
		"MONO" | "FC" | "RC" | "TC" | "TFC" | "TRC" => Some(Side::Both),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	mod system;

	fn props<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
		move |key| pairs.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
	}

	#[test]
	fn a_flatpak_client_is_its_app_not_its_sandbox_pid() {
		let owner = Owner::from_props(props(&[
			("pipewire.access.portal.app_id", "com.example.Game"),
			("pipewire.access.portal.instance_id", "42"),
			("application.process.id", "2"),
			("pipewire.access", "flatpak"),
		]));
		assert_eq!(owner, Some(Owner::Flatpak("com.example.Game".into())));
	}

	/// Older PipeWire, such as the 1.0 releases LTS distributions ship, sets no
	/// instance id, and the app id alone names the client.
	#[test]
	fn a_flatpak_client_without_an_instance_id_is_still_its_app() {
		let owner = Owner::from_props(props(&[
			("pipewire.access.portal.app_id", "com.example.Game"),
			("application.process.id", "2"),
			("pipewire.access", "flatpak"),
		]))
		.unwrap();
		assert!(Application::new("com.example.Game").owns(&owner));
	}

	#[test]
	fn a_sandbox_without_an_app_id_has_no_owner() {
		let owner = Owner::from_props(props(&[
			("pipewire.access", "flatpak"),
			("application.process.id", "2"),
		]));
		assert_eq!(owner, None);
	}

	#[test]
	fn a_pulse_client_is_the_pid_it_reports_not_the_servers() {
		let pulse = [("client.api", "pipewire-pulse"), ("pipewire.sec.pid", "100")];
		assert_eq!(Owner::from_props(props(&pulse)), None);

		let reported = [
			("client.api", "pipewire-pulse"),
			("pipewire.sec.pid", "100"),
			("application.process.id", "200"),
		];
		assert_eq!(Owner::from_props(props(&reported)), Some(Owner::Process(200)));
	}

	#[test]
	fn a_native_client_is_its_socket_peer_not_the_pid_it_reports() {
		assert_eq!(
			Owner::from_props(props(&[("pipewire.sec.pid", "300"), ("application.process.id", "7")])),
			Some(Owner::Process(300))
		);
		assert_eq!(Owner::from_props(props(&[("application.process.id", "300")])), None);
		assert_eq!(Owner::from_props(props(&[("pipewire.sec.pid", "0")])), None);
	}

	#[test]
	fn names_come_from_the_identity() {
		assert_eq!(name("com.discordapp.Discord"), "Discord");
		assert_eq!(name("/usr/lib/firefox/firefox-bin"), "firefox-bin");
	}

	#[test]
	fn stat_fields_survive_a_command_with_parens_and_spaces() {
		let stat = "1234 (my (odd) app) Z 99 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 3 0 5678 1000 50";
		assert_eq!(stat_fields(stat), Some(('Z', 99)));
		assert_eq!(stat_fields("1234 (truncated) S"), None);
	}

	#[test]
	fn a_zombie_is_not_alive() {
		use std::io::Read;

		let mut child = std::process::Command::new("true")
			.stdout(std::process::Stdio::piped())
			.spawn()
			.unwrap();
		let pid = child.id();
		// Its stdout closes as it exits, and unreaped it then stays a zombie.
		child.stdout.take().unwrap().read_to_end(&mut Vec::new()).unwrap();
		while alive(pid) {
			std::thread::yield_now();
		}
		assert_eq!(stat(pid).map(|(state, _)| state), Some('Z'));
		child.wait().unwrap();
		assert!(alive(std::process::id()));
	}

	#[test]
	fn this_process_runs_under_its_own_executable_and_its_parents() {
		let us = std::process::id();
		let ours = executable(us).expect("our own executable");
		assert!(runs_under(us, &ours));
		let parent = parent(us).unwrap();
		if let Some(theirs) = executable(parent).filter(|theirs| *theirs != ours) {
			assert!(runs_under(us, &theirs));
			assert!(!runs_under(parent, &ours));
		}
		assert!(!runs_under(us, "/nonexistent/moq-audio-test-app"));
	}

	#[test]
	fn an_executable_is_every_process_running_it() {
		let us = std::process::id();
		let app = Application::new(&executable(us).expect("our own executable"));
		assert!(app.processes().unwrap().contains(&us));
		assert!(app.runs(us));
		assert!(app.owns(&Owner::Process(us)));
		assert!(!app.owns(&Owner::Flatpak("com.example.Game".into())));
	}

	#[test]
	fn a_missing_application_has_no_processes() {
		let app = Application::new("/nonexistent/moq-audio-test-app");
		assert_eq!(app.processes().unwrap(), Vec::<u32>::new());
	}

	#[test]
	fn the_flatpak_app_id_is_in_its_application_section() {
		let info = "[Application]\nname=com.example.Game\nruntime=runtime/x\n\n[Instance]\nname=other\n";
		assert_eq!(flatpak_app(info), Some("com.example.Game"));
		assert_eq!(flatpak_app("[Instance]\nname=other\n"), None);
	}

	/// Every live sandbox of the app counts, so an app that starts sandboxes of
	/// its own runs until the last one exits.
	#[test]
	fn flatpak_sandboxes_are_found_by_app_id_and_live_pid() {
		// A random name, from the standard library's randomly seeded hasher.
		let unique = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), 0u8);
		let dir = std::env::temp_dir().join(format!("moq-audio-flatpak-{unique:016x}"));
		// Fails rather than reuse a directory left by another run.
		std::fs::create_dir(&dir).unwrap();
		let record = |instance: &str, app: &str, pid: u32| {
			let path = dir.join(instance);
			std::fs::create_dir(&path).unwrap();
			std::fs::write(path.join("info"), format!("[Application]\nname={app}\n")).unwrap();
			std::fs::write(path.join("pid"), format!("{pid}\n")).unwrap();
		};
		let us = std::process::id();
		let parent = parent(us).unwrap();
		record("1", "com.example.Game", us);
		record("2", "com.example.Other", us);
		record("4", "com.example.Game", parent);
		// No live process has the largest pid Linux could assign.
		record("3", "com.example.Game", u32::MAX);
		std::fs::create_dir(dir.join("1-private")).unwrap();

		// Only the specified instance counts for system capture, even
		// when a second copy of the same app belongs to another tree.
		let recorder = Recorder {
			peer: us,
			flatpak: None,
			snap: None,
			instances: Some(dir.clone()),
		};
		for (instance, included) in [("1", false), ("4", true), ("4/../1", true), ("5", true)] {
			assert_eq!(
				recorder.includes(props(&[
					("pipewire.sec.pid", "4294967295"),
					("pulse.server.type", "unix"),
					("pipewire.access.portal.app_id", "com.example.Game"),
					("pipewire.access.portal.instance_id", instance),
				])),
				Ok(included)
			);
		}
		let found = flatpak_sandboxes(&dir, "com.example.Game");
		std::fs::remove_dir_all(&dir).unwrap();
		let mut expected = vec![us, parent];
		expected.sort_unstable();
		assert_eq!(found, expected);
	}

	#[test]
	fn a_flatpak_app_owns_every_client_with_its_app_id() {
		let app = Application::new("com.example.Game");
		assert!(app.owns(&Owner::Flatpak("com.example.Game".into())));
		assert!(!app.owns(&Owner::Flatpak("com.example.Other".into())));
		assert!(!app.owns(&Owner::Process(std::process::id())));
	}

	#[test]
	fn surround_channels_fold_onto_their_side() {
		assert_eq!(side("FL"), Some(Side::Left));
		assert_eq!(side("RR"), Some(Side::Right));
		assert_eq!(side("MONO"), Some(Side::Both));
		assert_eq!(side("FC"), Some(Side::Both));
		assert_eq!(side("LFE"), None);
		assert_eq!(side("AUX0"), None);
	}
}
