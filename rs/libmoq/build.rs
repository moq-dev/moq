use std::env;
use std::fs;
use std::path::PathBuf;

const LIB_NAME: &str = "moq";

// Migration shims for the 0.6 encoder kind names that 0.22 renamed to backend, kept as
// deprecated aliases. Delete them, and `compat()` below, at the next breaking
// libmoq release.

/// Defines `MOQ_DEPRECATED(note)`, empty where the compiler has no GNU attributes.
const DEPRECATED_MACRO: &str = "\
#if defined(__GNUC__) || defined(__clang__)
#define MOQ_DEPRECATED(note) __attribute__((deprecated(note)))
#else
#define MOQ_DEPRECATED(note)
#endif";

/// The 0.6 encoder kind enum, a deprecated alias of `moq_video_encoder_backend`.
const ENCODER_KIND_ALIAS: &str = "\
/**
 * Deprecated alias of `moq_video_encoder_backend`.
 */
typedef enum moq_video_encoder_kind {
  MOQ_VIDEO_ENCODER_KIND_AUTO MOQ_DEPRECATED(\"use MOQ_VIDEO_ENCODER_BACKEND_AUTO\") = MOQ_VIDEO_ENCODER_BACKEND_AUTO,
  MOQ_VIDEO_ENCODER_KIND_HARDWARE MOQ_DEPRECATED(\"use MOQ_VIDEO_ENCODER_BACKEND_HARDWARE\") = MOQ_VIDEO_ENCODER_BACKEND_HARDWARE,
  MOQ_VIDEO_ENCODER_KIND_SOFTWARE MOQ_DEPRECATED(\"use MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE\") = MOQ_VIDEO_ENCODER_BACKEND_SOFTWARE,
  MOQ_VIDEO_ENCODER_KIND_NAMED MOQ_DEPRECATED(\"use MOQ_VIDEO_ENCODER_BACKEND_NAMED\") = MOQ_VIDEO_ENCODER_BACKEND_NAMED,
} moq_video_encoder_kind MOQ_DEPRECATED(\"use moq_video_encoder_backend\");";

/// The scalar `backend` member cbindgen emits, which `compat()` rewrites.
const BACKEND_FIELD: &str = "  uint32_t backend;\n";

/// Gives `moq_video_encoder_output.backend` its deprecated 0.6 name, `kind`, sharing its
/// storage through an anonymous union, since cbindgen can't mark a field deprecated.
/// Anonymous unions are C11 and C++, so pre-C11 C (MSVC without `/std:c11` included) sees
/// only `backend`, which keeps the header building under `-std=c99 -pedantic-errors`.
fn compat(header: &str) -> String {
	const START: &str = "typedef struct moq_video_encoder_output {";
	const END: &str = "} moq_video_encoder_output;";
	let (before, rest) = header.split_once(START).expect("moq.h has no encoder output");
	let (encoder, after) = rest.split_once(END).expect("moq.h has no encoder output end");
	assert_eq!(
		encoder.matches(BACKEND_FIELD).count(),
		1,
		"moq.h has no single {BACKEND_FIELD:?} to rewrite"
	);
	let encoder = encoder.replace(
		BACKEND_FIELD,
		"\
#if defined(__cplusplus) || (defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L)
  union {
    uint32_t backend;
    /**
     * Deprecated alias of `backend`, sharing its storage.
     */
    MOQ_DEPRECATED(\"use backend\") uint32_t kind;
  };
#else
  uint32_t backend;
#endif
",
	);
	format!("{before}{START}{encoder}{END}{after}")
}

/// Every `pub enum moq_*` under `dir`, which the header must declare even when no signature
/// mentions them.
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

fn enums(dir: &std::path::Path, found: &mut Vec<String>) {
	for entry in fs::read_dir(dir).expect("Failed to read src") {
		let path = entry.expect("Failed to read src entry").path();
		if path.is_dir() {
			enums(&path, found);
		} else if path.extension().is_some_and(|ext| ext == "rs") {
			let source = fs::read_to_string(&path).expect("Failed to read source");
			found.extend(source.lines().filter_map(|line| {
				let name = line.trim().strip_prefix("pub enum ")?.split_whitespace().next()?;
				name.starts_with("moq_").then(|| name.to_string())
			}));
		}
	}
}

fn main() {
	let crate_dir = env::var("CARGO_MANIFEST_DIR").unwrap();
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
	let src = PathBuf::from(&crate_dir).join("src");
	rerun_sources(&src, &PathBuf::from(&crate_dir));

	let mut include = Vec::new();
	enums(&PathBuf::from(&crate_dir).join("src"), &mut include);
	include.sort();

	let include_dir = out_dir.join("include");
	fs::create_dir_all(&include_dir).expect("Failed to create include directory");
	let header = include_dir.join(format!("{}.h", LIB_NAME));
	let config = cbindgen::Config {
		header: Some("/* Error codes -1, -11, -12, -21 through -28, -32, and -39 are retired and reserved. */".into()),
		// cbindgen.toml is never loaded (see its header comment), so the generated
		// header has no include guard unless we ask for one here. Without it a
		// project reaching moq.h down two include paths gets redefinition errors.
		pragma_once: true,
		// C++ has to see these declarations with C linkage. Emitting the `extern "C"`
		// block here saves every C++ consumer from wrapping the include by hand, which
		// also wraps the system headers moq.h pulls in.
		cpp_compat: true,
		after_includes: Some(DEPRECATED_MACRO.into()),
		trailer: Some(ENCODER_KIND_ALIAS.into()),
		export: cbindgen::ExportConfig {
			// These enums cross the ABI as plain `uint32_t`, so that an unknown
			// discriminant from C is an error rather than UB. That leaves no signature
			// referencing them, and cbindgen emits only what a signature reaches, so
			// name them all here: without this a C caller has to hardcode the integers.
			include,
			..Default::default()
		},
		..Default::default()
	};
	// From the source alone: `with_crate` asks `cargo metadata`, which needs the
	// workspace and the registry, and a per-crate Nix build has neither.
	let mut generated = Vec::new();
	cbindgen::Builder::new()
		.with_src(PathBuf::from(&crate_dir).join("src/lib.rs"))
		.with_config(config)
		.with_language(cbindgen::Language::C)
		.generate()
		.expect("Unable to generate bindings")
		.write(&mut generated);
	let generated = String::from_utf8(generated).expect("moq.h is not UTF-8");
	let generated = compat(&generated);
	// Rewrite only on a change, as cbindgen's own `write_to_file` does, so an unchanged
	// header keeps its mtime and C consumers don't rebuild everything including it.
	if fs::read_to_string(&header).ok().as_deref() != Some(generated.as_str()) {
		fs::write(&header, generated).expect("Failed to write moq.h");
	}
}
