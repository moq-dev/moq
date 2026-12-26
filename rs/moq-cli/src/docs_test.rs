//! The hand-written pages that cite `moq` against its compiled spec: every command, flag, and
//! `MOQ_*` variable exists, and the defaults they state are the ones in force.

#[path = "../../moq-relay/tests/integration/docs/cite.rs"]
mod cite;

use cite::{Page, Program, claims, help, same};
use moq_tokio::cli::Duration;

use crate::args::{Cli, Stage};

const GUIDE: Page = Page {
	path: "doc/bin/cli.md",
	text: include_str!("../../../doc/bin/cli.md"),
};
const README: Page = Page {
	path: "rs/moq-cli/README.md",
	text: include_str!("../README.md"),
};
/// Pages about the relay, which run `moq` in passing.
const RELAY: [Page; 3] = [
	Page {
		path: "doc/bin/relay/config.md",
		text: include_str!("../../../doc/bin/relay/config.md"),
	},
	Page {
		path: "doc/bin/relay/http.md",
		text: include_str!("../../../doc/bin/relay/http.md"),
	},
	Page {
		path: "rs/moq-relay/README.md",
		text: include_str!("../../moq-relay/README.md"),
	},
];

/// The guide's page per verb, as (path, text), listed so a new page is checked too.
fn verbs() -> Vec<(String, String)> {
	let root = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
	let mut pages: Vec<_> = std::fs::read_dir(root.join("../../doc/bin/cli"))
		.expect("the guide's pages")
		.map(|entry| entry.expect("a readable entry").path())
		.filter(|path| path.extension().is_some_and(|extension| extension == "md"))
		.map(|path| {
			let name = path.file_name().expect("a file name").to_string_lossy();
			let text = std::fs::read_to_string(&path).expect("a readable page");
			(format!("doc/bin/cli/{name}"), text)
		})
		.collect();
	assert!(!pages.is_empty(), "doc/bin/cli has no pages");
	pages.sort();
	pages
}

/// The defaults that live in a runtime constant, so the spec declares none.
fn runtime() -> [(&'static str, String); 4] {
	let ingest = moq_mux::Ingest::default();
	let listen = moq_tokio::listen::Config::default().resolved_timeout().unwrap();
	[
		("--max-age", ingest.max_age.expect("a finite max age")),
		("--linger", ingest.linger),
		("--drain-timeout", moq_relay::DEFAULT_DRAIN_TIMEOUT),
		("--listen-timeout", listen.expect("a finite timeout")),
	]
	.map(|(flag, default)| (flag, Duration::from(default).to_string()))
}

fn moq<'a>(runtime: &'a [(&'static str, String)]) -> Program<'a> {
	Program {
		name: "moq",
		root: Cli::spec().root,
		stage: Some(Stage::spec().root),
		runtime,
	}
}

#[test]
fn pages_match_the_spec() {
	let runtime = runtime();
	let moq = moq(&runtime);
	let verbs = verbs();
	let verbs = verbs.iter().map(|(path, text)| Page { path, text });
	let wrong: Vec<_> = [GUIDE, README]
		.into_iter()
		.chain(verbs)
		.flat_map(|page| moq.audit(&page, true))
		.chain(RELAY.iter().flat_map(|page| moq.audit(page, false)))
		.collect();
	assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The guide and `--help` both state each default the spec can't.
#[test]
fn runtime_defaults_are_stated() {
	let runtime = runtime();
	let verbs = verbs();
	let claims: Vec<_> = std::iter::once(GUIDE.text)
		.chain(verbs.iter().map(|(_, text)| text.as_str()))
		.flat_map(claims)
		.collect();
	for (name, default) in &runtime {
		assert!(
			claims.iter().any(|claim| claim.flag == *name),
			"the guide no longer states a default for `{name}`"
		);

		let flags = moq(&runtime).flags(&[]);
		let flag = flags.iter().find(|flag| flag.flag().longs.contains(&&name[2..]));
		let help = help(flag.expect("a declared flag"));
		let stated = help
			.split_once("efaults to ")
			.and_then(|(_, rest)| rest.split(['.', ';', ',']).next());
		assert!(
			stated.is_some_and(|stated| same(stated, default)),
			"`{name} --help` states {stated:?}, but the default is {default}"
		);
	}
}
