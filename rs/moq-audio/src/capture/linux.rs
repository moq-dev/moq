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
	/// One instance of a Flatpak app. Its process ids are the sandbox's own, so
	/// the host's process tree says nothing about it.
	Flatpak { app: String, instance: String },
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
			let instance = prop("pipewire.access.portal.instance_id")?;
			return Some(Self::Flatpak {
				app: app.to_string(),
				instance: instance.to_string(),
			});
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
			Self::Flatpak { app, .. } => Some(app.clone()),
			Self::Process(pid) => executable(*pid),
		}
	}

	/// Whether this owner is this process.
	pub(super) fn is_us(&self) -> bool {
		matches!(self, Self::Process(pid) if *pid == std::process::id())
	}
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

/// One running instance of an application, the one a capture follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Instance {
	/// A Flatpak instance and the host pid of its sandbox.
	Flatpak { instance: String, pid: u32 },
	/// The root process of an unsandboxed application.
	Process { pid: u32 },
}

impl Instance {
	/// The host process whose exit ends the instance.
	pub(super) fn pid(&self) -> u32 {
		match self {
			Self::Flatpak { pid, .. } | Self::Process { pid } => *pid,
		}
	}

	/// Whether a client opened by `owner` belongs to this instance: the same
	/// Flatpak instance, or a process in this root's tree.
	pub(super) fn owns(&self, owner: &Owner) -> bool {
		match (self, owner) {
			(Self::Flatpak { instance, .. }, Owner::Flatpak { instance: other, .. }) => instance == other,
			(Self::Process { pid: root }, Owner::Process(pid)) => descends(*pid, *root),
			_ => false,
		}
	}
}

/// The one running instance of application `id`.
///
/// Fails with [`Error::Device`] when none runs or several do, matching
/// Windows: a capture names one instance, and guessing between several would
/// capture the wrong one.
pub(super) fn resolve(id: &str) -> Result<Instance, Error> {
	let instances = match flatpak(id) {
		true => flatpak_instances(&flatpak_dir()?, id),
		false => {
			let running = processes(id);
			roots(&running)
				.into_iter()
				.map(|root| Instance::Process { pid: root.pid })
				.collect()
		}
	};
	match instances.as_slice() {
		[] => Err(Error::Device(format!("application {id:?} is not running"))),
		[instance] => Ok(instance.clone()),
		instances => {
			let pids: Vec<String> = instances.iter().map(|instance| instance.pid().to_string()).collect();
			Err(Error::Device(format!(
				"{} separate instances of application {id:?} are running (processes {}); capture needs exactly one",
				instances.len(),
				pids.join(", ")
			)))
		}
	}
}

/// A running process, placed in the process tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Process {
	pid: u32,
	parent: u32,
	/// When the process started, in clock ticks since boot.
	started: u64,
}

/// The processes running `executable` that this process can inspect.
fn processes(executable: &str) -> Vec<Process> {
	let Ok(entries) = std::fs::read_dir("/proc") else {
		return Vec::new();
	};
	entries
		.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
		.filter(|&pid| self::executable(pid).as_deref() == Some(executable))
		.filter_map(process)
		.collect()
}

/// The executable's path, or `None` once the process is gone or is not ours to
/// inspect. A binary replaced on disk while running keeps its path.
fn executable(pid: u32) -> Option<String> {
	let path = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
	let path = path.to_str()?;
	Some(path.strip_suffix(" (deleted)").unwrap_or(path).to_string())
}

fn process(pid: u32) -> Option<Process> {
	let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	let (parent, started) = stat_fields(&stat)?;
	Some(Process { pid, parent, started })
}

/// The parent pid and start time from a `/proc/<pid>/stat` line.
fn stat_fields(stat: &str) -> Option<(u32, u64)> {
	// The command name is parenthesized and may itself hold spaces and parens,
	// so the fields start after the last `)`. They count from the state, field 3.
	let fields: Vec<&str> = stat.get(stat.rfind(')')? + 1..)?.split_whitespace().collect();
	let parent = fields.get(4 - 3)?.parse().ok()?;
	let started = fields.get(22 - 3)?.parse().ok()?;
	Some((parent, started))
}

/// The processes no other in `running` started. A parent that started after its
/// child is an unrelated process that reused the parent's id.
fn roots(running: &[Process]) -> Vec<Process> {
	running
		.iter()
		.filter(|child| {
			!running
				.iter()
				.any(|parent| parent.pid == child.parent && parent.pid != child.pid && parent.started <= child.started)
		})
		.copied()
		.collect()
}

/// Deeper than any real process tree, so a corrupt chain cannot loop.
const MAX_DEPTH: usize = 1024;

/// Whether `pid` is `root` or one of its descendants.
fn descends(pid: u32, root: u32) -> bool {
	let mut current = pid;
	for _ in 0..MAX_DEPTH {
		if current == root {
			return true;
		}
		match process(current) {
			Some(process) if process.parent > 1 && process.parent != current => current = process.parent,
			_ => return false,
		}
	}
	false
}

/// Where Flatpak records its running instances: one directory per instance,
/// named by its instance id, holding the app's `info` and the sandbox's `pid`.
fn flatpak_dir() -> Result<PathBuf, Error> {
	let runtime = std::env::var_os("XDG_RUNTIME_DIR")
		.ok_or_else(|| Error::Device("XDG_RUNTIME_DIR is not set, so Flatpak instances cannot be found".into()))?;
	Ok(PathBuf::from(runtime).join(".flatpak"))
}

/// The live instances of Flatpak app `app` recorded under `dir`.
fn flatpak_instances(dir: &Path, app: &str) -> Vec<Instance> {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return Vec::new();
	};
	let mut instances: Vec<Instance> = entries
		.filter_map(|entry| {
			let entry = entry.ok()?;
			let instance = entry.file_name().to_str()?.to_string();
			// `<instance>-private` holds the sandbox's own runtime files.
			if !instance.bytes().all(|byte| byte.is_ascii_digit()) {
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
			std::path::Path::new(&format!("/proc/{pid}"))
				.exists()
				.then_some(Instance::Flatpak { instance, pid })
		})
		.collect();
	instances.sort_by_key(Instance::pid);
	instances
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

	fn props<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<&'a str> {
		move |key| pairs.iter().find(|(name, _)| *name == key).map(|(_, value)| *value)
	}

	#[test]
	fn a_flatpak_client_is_its_app_instance_not_its_sandbox_pid() {
		let owner = Owner::from_props(props(&[
			("pipewire.access.portal.app_id", "com.example.Game"),
			("pipewire.access.portal.instance_id", "42"),
			("application.process.id", "2"),
			("pipewire.access", "flatpak"),
		]));
		assert_eq!(
			owner,
			Some(Owner::Flatpak {
				app: "com.example.Game".into(),
				instance: "42".into()
			})
		);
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
		let stat = "1234 (my (odd) app) S 99 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 3 0 5678 1000 50";
		assert_eq!(stat_fields(stat), Some((99, 5678)));
		assert_eq!(stat_fields("1234 (truncated) S"), None);
	}

	fn proc(pid: u32, parent: u32, started: u64) -> Process {
		Process { pid, parent, started }
	}

	#[test]
	fn the_root_is_the_instance_no_other_started() {
		let running = [proc(10, 1, 1), proc(20, 10, 3), proc(30, 20, 4)];
		assert_eq!(roots(&running), vec![proc(10, 1, 1)]);

		let separate = [proc(10, 1, 1), proc(40, 2, 2)];
		assert_eq!(roots(&separate).len(), 2);
	}

	#[test]
	fn a_parent_younger_than_its_child_reused_the_pid() {
		// Process 10 exited and its id went to an unrelated, later process.
		let running = [proc(10, 1, 9), proc(20, 10, 3)];
		assert_eq!(roots(&running).len(), 2);
	}

	#[test]
	fn this_process_descends_from_itself_and_its_parent() {
		let us = std::process::id();
		assert!(descends(us, us));
		let parent = process(us).unwrap().parent;
		assert!(descends(us, parent));
		assert!(!descends(parent, us));
	}

	#[test]
	fn this_process_resolves_by_its_own_executable() {
		let exe = executable(std::process::id()).expect("our own executable");
		assert!(processes(&exe).iter().any(|process| process.pid == std::process::id()));
	}

	#[test]
	fn a_missing_application_is_not_running() {
		let err = resolve("/nonexistent/moq-audio-test-app").unwrap_err();
		assert!(matches!(err, Error::Device(message) if message.contains("not running")));
	}

	#[test]
	fn the_flatpak_app_id_is_in_its_application_section() {
		let info = "[Application]\nname=com.example.Game\nruntime=runtime/x\n\n[Instance]\nname=other\n";
		assert_eq!(flatpak_app(info), Some("com.example.Game"));
		assert_eq!(flatpak_app("[Instance]\nname=other\n"), None);
	}

	#[test]
	fn flatpak_instances_are_found_by_app_id_and_live_pid() {
		let dir = std::env::temp_dir().join(format!("moq-audio-flatpak-{}", std::process::id()));
		let record = |instance: &str, app: &str, pid: u32| {
			let path = dir.join(instance);
			std::fs::create_dir_all(&path).unwrap();
			std::fs::write(path.join("info"), format!("[Application]\nname={app}\n")).unwrap();
			std::fs::write(path.join("pid"), format!("{pid}\n")).unwrap();
		};
		let us = std::process::id();
		record("1", "com.example.Game", us);
		record("2", "com.example.Other", us);
		// No live process has the largest pid Linux could assign.
		record("3", "com.example.Game", u32::MAX);
		std::fs::create_dir_all(dir.join("1-private")).unwrap();

		let found = flatpak_instances(&dir, "com.example.Game");
		std::fs::remove_dir_all(&dir).unwrap();
		assert_eq!(
			found,
			vec![Instance::Flatpak {
				instance: "1".into(),
				pid: us
			}]
		);
	}

	#[test]
	fn an_instance_owns_only_its_own_clients() {
		let flatpak = Instance::Flatpak {
			instance: "7".into(),
			pid: 1,
		};
		let same = Owner::Flatpak {
			app: "a".into(),
			instance: "7".into(),
		};
		let other = Owner::Flatpak {
			app: "a".into(),
			instance: "8".into(),
		};
		assert!(flatpak.owns(&same));
		assert!(!flatpak.owns(&other));
		assert!(!flatpak.owns(&Owner::Process(1)));

		let us = std::process::id();
		let tree = Instance::Process { pid: us };
		assert!(tree.owns(&Owner::Process(us)));
		assert!(!tree.owns(&same));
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
