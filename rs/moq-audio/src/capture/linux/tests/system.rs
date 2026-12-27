use super::*;

fn host() -> Recorder {
	Recorder {
		peer: std::process::id(),
		flatpak: None,
		snap: None,
		instances: None,
	}
}

fn pulse(recorder: &Recorder, properties: &[(&str, &str)]) -> Result<bool, &'static str> {
	let local = props(&[
		("client.api", "pipewire-pulse"),
		("pipewire.sec.pid", "4294967295"),
		("pulse.server.type", "unix"),
	]);
	let supplied = props(properties);
	recorder.includes(|key| supplied(key).or_else(|| local(key)))
}

#[test]
fn native_and_alsa_use_the_daemons_pid_even_in_a_sandbox() {
	let us = std::process::id();
	let here = host();
	let pid = us.to_string();
	let other = parent(us).unwrap().to_string();
	for api in ["alsa", "pipewire"] {
		for (owner, reported, included) in [(&pid, &other, false), (&other, &pid, true)] {
			assert_eq!(
				here.includes(props(&[
					("client.api", api),
					("pipewire.sec.pid", owner),
					("pipewire.sec.flatpak", "true"),
					("application.process.id", reported),
				])),
				Ok(included)
			);
		}
	}
	assert!(here.includes(props(&[("application.process.id", &other)])).is_err());
	assert!(here.includes(props(&[("pipewire.sec.pid", "0")])).is_err());
}

#[test]
fn flatpak_recorder_excludes_its_whole_app_in_the_host_namespace() {
	let here = Recorder {
		peer: 100,
		flatpak: Some("example.Recorder".into()),
		..host()
	};
	for (peer, app, included) in [
		("100", "example.Other", false),
		("101", "example.Recorder", false),
		("102", "example.Other", true),
	] {
		assert_eq!(
			here.includes(props(&[
				("pipewire.sec.pid", peer),
				("pipewire.access.portal.app_id", app),
				("application.process.id", "2")
			])),
			Ok(included)
		);
	}
	assert!(
		here.includes(props(&[("pipewire.sec.pid", "101"), ("pipewire.access", "flatpak")]))
			.is_err()
	);
}

#[test]
fn pulse_requires_a_local_identifiable_owner_outside_our_tree() {
	let us = std::process::id();
	let here = host();
	let pid = us.to_string();
	let other = parent(us).unwrap();
	let path = executable(other).unwrap();
	let name = Path::new(&path).file_name().unwrap().to_str().unwrap();
	let other = other.to_string();
	let mut pulse = vec![
		("client.api", "pipewire-pulse"),
		("pipewire.sec.pid", "4294967295"),
		("pulse.server.type", "unix"),
	];
	assert!(here.includes(props(&pulse)).is_err());
	pulse.push(("application.process.id", &pid));
	assert_eq!(here.includes(props(&pulse)), Ok(false));
	pulse[3].1 = &other;
	assert_eq!(here.includes(props(&pulse)), Ok(true));
	let deleted = format!("{name} (deleted)");
	pulse.push(("application.process.binary", &deleted));
	assert_eq!(here.includes(props(&pulse)), Ok(true));
	pulse[4].1 = "wrong";
	assert!(here.includes(props(&pulse)).is_err());
	pulse[4].1 = name;
	assert_eq!(here.includes(props(&pulse)), Ok(true));
	pulse[2].1 = "tcp";
	assert!(here.includes(props(&pulse)).is_err());
	pulse[2].1 = "unix";
	pulse[3].1 = pulse[1].1;
	assert!(here.includes(props(&pulse)).is_err());
}

#[test]
fn sandboxed_pulse_ignores_namespace_local_pids_on_the_host() {
	let here = host();
	for marker in [
		("pipewire.access.portal.app_id", "example.Player"),
		("pipewire.snap.id", "player"),
		("pipewire.access", "flatpak"),
		("pipewire.sec.flatpak", "true"),
	] {
		assert_eq!(pulse(&here, &[marker]), Ok(true));
		assert!(pulse(&here, &[marker, ("pulse.server.type", "tcp")]).is_err());
		// Neither our own PID nor a matching unrelated host process
		// establishes ownership inside the sandbox.
		for reported in [here.peer, parent(here.peer).unwrap()] {
			let path = executable(reported).unwrap();
			let name = Path::new(&path).file_name().unwrap().to_str().unwrap();
			assert_eq!(
				pulse(
					&here,
					&[
						marker,
						("application.process.id", &reported.to_string()),
						("application.process.binary", name),
					]
				),
				Ok(true)
			);
		}
	}
}

#[test]
fn flatpak_recorder_compares_sandbox_ids_and_skips_unidentified_pulse() {
	let here = Recorder {
		peer: 100,
		flatpak: Some("example.Recorder".into()),
		..host()
	};
	for (app, included) in [("example.Recorder", false), ("example.Player", true)] {
		let marker = ("pipewire.access.portal.app_id", app);
		assert_eq!(pulse(&here, &[marker, ("application.process.id", "2")]), Ok(included));
		assert!(pulse(&here, &[marker, ("pulse.server.type", "tcp")]).is_err());
	}
	assert_eq!(pulse(&here, &[("pipewire.snap.id", "player")]), Ok(true));
	assert!(pulse(&here, &[("pipewire.access", "flatpak")]).is_err());
	assert!(pulse(&here, &[("application.process.id", "2")]).is_err());
}

#[test]
fn snap_recorder_compares_the_instance_name_across_commands() {
	assert_eq!(snap_instance("snap.recorder_a.player (enforce)"), Some("recorder_a"));
	assert_eq!(snap_instance("unconfined"), None);
	let here = Recorder {
		snap: Some("recorder_a".into()),
		..host()
	};
	assert_eq!(pulse(&here, &[("pipewire.snap.id", "recorder_a")]), Ok(false));
	assert_eq!(pulse(&here, &[("pipewire.snap.id", "recorder_b")]), Ok(true));
	assert!(pulse(&here, &[("pipewire.snap.id", "unknown")]).is_err());
	assert!(pulse(&here, &[("pipewire.snap.id", "")]).is_err());
}

#[test]
fn ancestry_must_prove_a_different_tree() {
	assert_eq!(outside_tree(9, 7, |pid| Some(pid - 1)), Some(false));
	assert_eq!(outside_tree(6, 7, |pid| Some(pid - 1)), Some(true));
	assert_eq!(outside_tree(9, 7, |_| None), None);
	assert_eq!(outside_tree(9, 7, |_| Some(0)), None);
	assert_eq!(outside_tree(9, 7, |pid| Some(pid + 1)), None);
}
