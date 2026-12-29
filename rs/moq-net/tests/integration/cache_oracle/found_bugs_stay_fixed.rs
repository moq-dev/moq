//! Every script in [`CASES`] breaks what [`KNOWN`] says it does and nothing else, split across
//! tests that run at once.

use super::*;

/// How many tests split the scripts, each taking every one of them this far apart.
const SHARDS: usize = 8;

/// Every script's name and path, in the order the shards deal them out.
fn scripts() -> Vec<(String, PathBuf)> {
	let root = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
	let cases = std::fs::read_dir(PathBuf::from(root).join(CASES)).expect("the shared cases");
	let mut paths: Vec<PathBuf> = cases.map(|case| case.unwrap().path()).collect();
	paths.sort();
	let name = |path: &PathBuf| path.file_stem().unwrap().to_str().unwrap().to_string();
	paths.into_iter().map(|path| (name(&path), path)).collect()
}

/// Replay the scripts of one shard. Only the default schedule must break all that [`KNOWN`] says,
/// as some of the bugs need their tasks in order.
fn replay_shard(shard: usize) {
	let replay = replay();
	let known: BTreeMap<_, _> = (KNOWN.iter())
		.flat_map(|known| known.cases.iter().map(|(case, rules)| (*case, (known.issue, *rules))))
		.collect();
	let seed = env("KIO_SIM_SEED", SEED);
	let scheduled = ["KIO_SIM_SEED", "KIO_SIM_SCHEDULE", "KIO_SIM_PROBE"].map(std::env::var_os);
	let default = scheduled.iter().all(Option::is_none);
	let scripts: Vec<_> = scripts().into_iter().skip(shard).step_by(SHARDS).collect();
	let ours = |script: &str| scripts.iter().any(|(name, _)| name == script);
	// Whichever of its scripts reaches a branch, so that together the shards must reach them all.
	let sites = RECOVERY.iter().filter(|(_, script)| ours(script));
	let mut coverage = Assertions::new(sites.map(|(site, _)| *site));
	let mut wrong = Vec::new();
	for (name, path) in &scripts {
		let case = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap_or_else(|err| panic!("{name}: {err}"));
		let (issue, rules) = known.get(name.as_str()).copied().unwrap_or_default();
		let excused: BTreeSet<Rule> = rules.iter().copied().collect();
		match coverage.observe(|| attempt(&replay, seed, case, &excused)) {
			Ok(broke) => wrong.extend(fixed_expectation(name, issue, &excused, &broke, default)),
			// Its panic is already printed, with the command that replays it.
			Err(_) => wrong.push(format!("{name} breaks more than {excused:?}")),
		}
	}
	assert!(wrong.is_empty(), "{wrong:#?}");
	coverage.verify();
}

/// One test per shard, and [`SHARDS`] of them.
macro_rules! shards {
	($($name:ident = $shard:literal),* $(,)?) => {
		$(
			#[test]
			fn $name() {
				replay_shard($shard);
			}
		)*

		#[test]
		fn every_shard_runs() {
			assert_eq!([$($shard),*], std::array::from_fn::<usize, SHARDS, _>(|shard| shard));
		}
	};
}

shards! {
	shard_0 = 0,
	shard_1 = 1,
	shard_2 = 2,
	shard_3 = 3,
	shard_4 = 4,
	shard_5 = 5,
	shard_6 = 6,
	shard_7 = 7,
}

/// No shard drops what names a script that is gone: a bug of [`KNOWN`]'s, or a script
/// that reaches a branch of [`RECOVERY`]'s.
#[test]
fn every_named_script_exists() {
	let scripts: BTreeSet<String> = scripts().into_iter().map(|(name, _)| name).collect();
	let known = KNOWN.iter().flat_map(|known| known.cases).map(|(case, _)| *case);
	let named = known.chain(RECOVERY.map(|(_, script)| script));
	let missing: Vec<&str> = named.filter(|name| !scripts.contains(*name)).collect();
	assert!(missing.is_empty(), "{missing:?} are named but have no script");
}
