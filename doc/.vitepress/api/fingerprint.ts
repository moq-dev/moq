import { createHash } from "node:crypto";
import { readdirSync, readFileSync, realpathSync, statSync } from "node:fs";
import { join, relative, resolve, sep } from "node:path";
import { TypeScript as ts } from "typedoc";
import type { Reference } from "./index";
import { Sources } from "./sources";

/**
 * Hash every file `generate` reads for `reference` plus each `extra` file or directory, such as
 * the generator and the lockfile, by path relative to `root`, so a checkout anywhere gets the same key.
 * The files parse into `sources`, where the conversions of any changed packages find them.
 */
export function fingerprints(
	{ root, packages }: Pick<Reference, "root" | "packages">,
	extra: string[],
	sources = new Sources(),
) {
	const keys = new Map<string, string>();
	root = realpathSync(root);
	const paths = new Set<string>();
	// The text each source file parsed from (`null` if absent). The conversions reuse these parses, so
	// a key hashes the same text even when a file changes on disk during the run.
	const parsed = new Map<string, string | null>();

	// Build each package's program as TypeDoc does, recording every file TypeScript reads, such as
	// sources, extended tsconfigs, and the manifests module resolution consults.
	const record = (path: string, ...source: [ts.SourceFile?]) => {
		paths.add(path);
		if (source.length) parsed.set(path, source[0]?.text ?? null);
	};
	const configHost: ts.ParseConfigFileHost = {
		...ts.sys,
		readFile: (path) => {
			record(path);
			return ts.sys.readFile(path);
		},
		onUnRecoverableConfigFileDiagnostic: (diagnostic) => {
			throw new Error(ts.flattenDiagnosticMessageText(diagnostic.messageText, "\n"));
		},
	};
	for (const path of extra) walk(path, paths);
	const common = digest(root, paths);

	for (const path of packages) {
		const dir = realpathSync(path);
		paths.clear();
		// TypeDoc reads each package's manifest and its own option files, which TypeScript never opens.
		for (const name of readdirSync(dir)) {
			if (/^(package\.json|tsdoc\.json|typedoc\..+)$/.test(name)) paths.add(join(dir, name));
		}
		const config = ts.getParsedCommandLineOfConfigFile(join(dir, "tsconfig.json"), undefined, configHost);
		if (!config) throw new Error(`${dir}/tsconfig.json: unreadable`);
		ts.createProgram({
			rootNames: config.fileNames,
			options: config.options,
			host: sources.host(config.options, record),
		});
		const key = createHash("sha256")
			.update(common)
			.update(relative(root, dir))
			.update(digest(root, paths, parsed))
			.digest("hex");
		keys.set(dir, key);
	}
	return keys;
}

function digest(root: string, paths: Set<string>, parsed = new Map<string, string | null>()) {
	const files = new Map<string, string>();
	for (const path of paths) {
		const real = resolved(path);
		const name = relative(root, real);
		// The lockfile covers installed dependencies; lookups above the checkout, such as for a
		// parent's package.json, differ between checkouts and change nothing they render.
		if (name.startsWith(`..${sep}`) || name.split(sep).includes("node_modules")) continue;
		files.set(name, path);
	}
	const hash = createHash("sha256");
	for (const name of [...files.keys()].sort()) {
		const path = files.get(name) as string;
		const real = resolved(path);
		const content = parsed.has(path)
			? (parsed.get(path) ?? undefined)
			: statSync(real, { throwIfNoEntry: false })?.isFile()
				? readFileSync(real)
				: undefined;
		hash.update(
			`${name}\0${content === undefined ? "absent" : createHash("sha256").update(content).digest("hex")}\0`,
		);
	}
	return hash.digest("hex");
}

// The real path, so a package reached through a workspace link counts as itself; a missing path stays as given.
function resolved(path: string): string {
	try {
		return realpathSync(path);
	} catch {
		return resolve(path);
	}
}

function walk(path: string, into: Set<string>) {
	if (!statSync(path).isDirectory()) {
		into.add(path);
		return;
	}
	for (const entry of readdirSync(path)) {
		if (entry !== "node_modules") walk(join(path, entry), into);
	}
}
