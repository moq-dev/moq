//! Shared build logic for the unpublished Rust harnesses. Like snek-v0.3.0's
//! tests/consumer/build.rs, reject stale materializations. We always have snek, so it
//! can check the full source ledger (including dependencies) and we always compile its
//! output from OUT_DIR.

use std::{
	collections::BTreeSet,
	env, fs,
	path::{Path, PathBuf},
	process::Command,
};

/// Emits the calling harness's generated Rust from its proven MIR into `OUT_DIR/generated`,
/// rejecting stale materializations and registering rerun directives for watched inputs.
pub fn emit() {
	for cfg in ["mir2rs_scalar", "mir2rs_test_sets"] {
		println!("cargo::rustc-check-cfg=cfg({cfg})");
	}
	for var in ["XDG_CACHE_HOME", "SNEK_ALLOW_MATERIALIZED"] {
		println!("cargo::rerun-if-env-changed={var}");
	}
	let snek = tool("RATTLE_HARNESS_SNEK", || {
		// Direct Cargo builds discover the translator themselves.
		println!("cargo::rerun-if-env-changed=PATH");
		find_tool("snek")
	});
	// Snek itself runs git ls-files. Check the runner's choice against Cargo's search path.
	let git = find_tool("git").canonicalize().expect("can't resolve git");
	let tracked = tool("RATTLE_HARNESS_GIT", || git.clone());
	assert_eq!(tracked, git, "Git changed after fetch");
	watch_sources();

	let here = env::current_dir().unwrap();
	let name = here.file_name().unwrap().to_str().unwrap();
	if Path::new("src/generated").try_exists().unwrap() {
		assert!(
			env::var("SNEK_ALLOW_MATERIALIZED").as_deref() == Ok("1"),
			"delete src/generated or explicitly set SNEK_ALLOW_MATERIALIZED=1"
		);
		check_generated(&snek);
	}

	let out = Path::new(&env::var_os("OUT_DIR").unwrap()).join("generated");
	let mut command = Command::new(snek);
	command.args(["rs", "emit", name, "--out"]).arg(out);
	if matches!(env::var("OPT_LEVEL").unwrap().as_str(), "s" | "z") {
		command.arg("--size");
	}
	// Capture stdout so `snek rs emit`'s `wrote <OUT_DIR>/generated` status line does not
	// leak checkout- or target-dir-specific paths into Cargo's build-script `output` file.
	let output = command.output().expect("can't run snek rs emit");
	assert!(
		output.status.success(),
		"snek rs emit failed with {}: {}{}. If the MIR is missing, run `snek fetch {name}`",
		output.status,
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr),
	);
}

fn tool(var: &str, discover: impl FnOnce() -> PathBuf) -> PathBuf {
	println!("cargo::rerun-if-env-changed={var}");
	let path = env::var_os(var).map(PathBuf::from).unwrap_or_else(discover);
	assert!(
		path.is_absolute() && path.is_file(),
		"{var} must name an absolute file: {}",
		path.display()
	);
	println!("cargo::rerun-if-changed={}", path.display());
	path
}

fn find_tool(name: &str) -> PathBuf {
	let executable = format!("{name}{}", env::consts::EXE_SUFFIX);
	let cwd = env::current_dir().unwrap();
	env::split_paths(&env::var_os("PATH").unwrap_or_default())
		.map(|dir| cwd.join(dir).join(&executable))
		.find(|path| path.is_file())
		.unwrap_or_else(|| panic!("can't find {executable} on PATH. Use the dev shell or .github/actions/snek"))
}

fn watch_sources() {
	println!("cargo::rerun-if-changed=../../snek.toml");
	println!("cargo::rerun-if-changed=mir");
	// Watch each contributing crate, including additions like its first lemmas/ directory.
	// Some entries (e.g. rattle/interpret) come from the executable itself.
	let sources = fs::read_to_string("mir/sources.sha256").expect("missing MIR source ledger");
	let crates: BTreeSet<_> = sources
		.lines()
		.filter_map(|line| {
			let (_, path) = line.split_once("  rattle/")?;
			Some(path.split_once('/')?.0)
		})
		.collect();
	for name in crates {
		let path = Path::new("..").join(name);
		if path.try_exists().unwrap() {
			println!("cargo::rerun-if-changed={}", path.display());
		}
	}
}

fn check_generated(snek: &Path) {
	let dir = Path::new("src/generated");
	let read = |name: &str| fs::read_to_string(dir.join(name)).unwrap();
	let manifest = read("manifest.sha256");
	let mut names = BTreeSet::new();
	for line in manifest.lines() {
		let (_, name) = line.split_once("  ").expect("invalid manifest.sha256");
		assert!(names.insert(name), "duplicate {name} in manifest.sha256");
	}
	let actual: BTreeSet<_> = fs::read_dir(dir)
		.unwrap()
		.map(|entry| entry.unwrap().file_name().into_string().unwrap())
		.filter(|name| name.ends_with(".rs") || name == "snek.toml")
		.collect();
	assert!(
		names.iter().copied().eq(actual.iter().map(String::as_str)),
		"stale src/generated file list"
	);
	let checksum = tool("RATTLE_HARNESS_SHA256SUM", || find_tool("sha256sum"));
	let status = Command::new(checksum)
		.current_dir(dir)
		.args(["--check", "--strict", "manifest.sha256"])
		.status()
		.expect("can't run sha256sum");
	assert!(status.success(), "stale src/generated contents");
	assert!(
		read("snek.toml") == fs::read_to_string("snek.toml").unwrap(),
		"stale generated snek.toml"
	);

	let hashes = fs::read_to_string("mir/rpkg.sha256").unwrap();
	let mir = hashes
		.lines()
		.find_map(|line| line.strip_suffix("  rpkg.json"))
		.expect("missing MIR hash");
	let digest = Command::new(snek).args(["rs", "translator-digest"]).output().unwrap();
	assert!(digest.status.success(), "can't identify the snek translator");
	let output = String::from_utf8(digest.stdout).unwrap();
	let translator = output.lines().next().unwrap();
	let root = read("lib.rs");
	for (key, value) in [("rpkg", mir), ("translator", translator)] {
		let header = format!("// snek-{key}-sha256: {value}");
		assert!(
			root.lines()
				.take_while(|line| line.starts_with("// "))
				.any(|line| line == header),
			"stale generated {key}"
		);
	}
}
