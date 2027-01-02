//! Rust test helpers shared across standalone Rattle workspaces.

mod inflate;
pub use inflate::Inflater;

/// Read a repository fixture at test time. A rustc input outside the standalone
/// workspace would prevent mbx from storing the test. Only the isolated Miri
/// interpreter needs the bytes embedded, since it cannot open files.
#[macro_export]
macro_rules! fixture {
	($path:literal) => {{
		#[cfg(miri)]
		let contents = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../", $path));
		#[cfg(not(miri))]
		let contents = std::fs::read_to_string(
			std::path::Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
				.join("../..")
				.join($path),
		)
		.expect($path);
		contents
	}};
}
