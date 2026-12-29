//! Has `snek` write the Rust of this crate's proven MIR.

use std::{env, path::Path, process::Command};

fn main() {
	println!("cargo::rerun-if-changed=snek.toml");
	println!("cargo::rerun-if-changed=mir/rpkg.sha256");
	// Another `snek` may write other Rust.
	let folders = env::var_os("PATH").unwrap_or_default();
	let mut found = env::split_paths(&folders).map(|it| it.join("snek"));
	if let Some(snek) = found.find(|it| it.is_file()) {
		println!("cargo::rerun-if-changed={}", snek.display());
	}
	let out = Path::new(&env::var("OUT_DIR").unwrap()).join("generated");
	let status = Command::new("snek")
		.args(["rs", "emit", "bridge_cases", "--out"])
		.arg(out)
		.status();
	match status {
		Ok(status) if status.success() => {}
		Ok(status) => panic!("`snek rs emit` failed with {status}: without the MIR, run `snek fetch bridge_cases`"),
		Err(error) => panic!("can't run `snek`: {error}. Use the dev shell, or .github/actions/snek"),
	}
}
