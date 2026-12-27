mod header;

use std::env;
use std::fs;
use std::path::PathBuf;

fn rerun_sources(dir: &std::path::Path, root: &std::path::Path) {
	for entry in fs::read_dir(dir).expect("Failed to read src") {
		let path = entry.expect("Failed to read src entry").path();
		if path.is_dir() {
			rerun_sources(&path, root);
		} else if path.extension().is_some_and(|ext| ext == "rs") {
			let relative = path.strip_prefix(root).expect("source is under crate root");
			if relative != std::path::Path::new("src/test.rs") {
				println!("cargo::rerun-if-changed={}", relative.display());
			}
		}
	}
}

fn main() {
	let crate_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
	// The header lands in OUT_DIR: cargo forbids writing anywhere else, and a
	// build cache that replays this script (mbx) restores OUT_DIR and nothing
	// more. Consumers ask cargo for the path (`build-script-executed` in
	// --message-format=json). moq.pc is not written here: its libdir has to name
	// the directory holding libmoq.a, which only exists once packaged (see
	// nix/overlay.nix), since cargo puts the staticlib outside OUT_DIR.
	let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

	// The `rerun-if-changed` below opts out of cargo's default "rerun when any
	// file in the package changes", so the sources cbindgen reads have to be
	// named explicitly or an edited signature leaves a stale header behind.
	let src = crate_dir.join("src");
	rerun_sources(&src, &crate_dir);

	header::generate(&crate_dir, &out_dir.join("include"));
}
