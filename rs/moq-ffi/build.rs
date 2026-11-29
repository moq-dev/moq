fn main() {
	println!("cargo:rerun-if-changed=build.rs");

	// Drop the cdylib's local symbols when linking a build without debug info, as a stripped
	// library would. The exported symbols stay, which is where UniFFI's bindgen reads the
	// `UNIFFI_META_*` metadata from on ELF, so every generator keeps working on the shipped
	// library. A full `strip = "symbols"` removes those too, and stripping after the link would
	// invalidate a Mach-O dylib's signature. Builds with debug info (dev, `profiling`) keep
	// every symbol for backtraces and attribution. An MSVC DLL carries no symbol table.
	let debug = std::env::var("DEBUG").is_ok_and(|debug| debug != "false");
	let msvc = std::env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|env| env == "msvc");
	if !debug && !msvc {
		println!("cargo:rustc-cdylib-link-arg=-Wl,-x");
	}
}
