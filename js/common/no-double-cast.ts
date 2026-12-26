// Rejects `as unknown as T` in every script Biome covers, outside the shrinking list in
// no-double-cast.allow. The cast hides a shape the compiler never checked, so a fake that drifts from the
// interface it stands in for still compiles. The list stays sorted and names only files that still
// double-cast, so a file's line goes with its last cast and the rule guards it from then on.
//
// This is a script, not a Biome plugin, so that shrinking the list never edits biome.jsonc, which would
// recheck the whole repository and every JS package. `just biome` runs it.

import { lstatSync, readFileSync } from "node:fs";
import { extname, join, resolve } from "node:path";
import { parse } from "@babel/parser";

const ALLOW = "js/common/no-double-cast.allow";
const MESSAGE =
	"Build a typed fake (a *.test-util.ts builder) or parse the value at the boundary instead of double-casting";
const SCRIPT = /\.([mc]?[jt]sx?|vue)$/;

// Finds nearly every candidate cheaply, so only the files that may double-cast are parsed.
const GAP = String.raw`(?:[\s()]|/\*[\s\S]*?\*/|//.*)+`;
const CAST = new RegExp(String.raw`\bas${GAP}unknown${GAP}as\b`, "g");

/** The 1-based line of each double cast in the source of `path`, outside comments and strings. */
export function doubleCasts(path: string, source: string): number[] {
	if (source.search(CAST) < 0) return [];
	if (extname(path) !== ".vue") return parsed(path, source);

	// Blank what each pass does not read, keeping its lines.
	const blank = (text: string) => text.replace(/[^\n]/g, " ");
	let scripts = "";
	const template = source
		.replace(/<!--[\s\S]*?-->/g, blank)
		.replace(
			/(<script\b[^>]*>)([\s\S]*?)(<\/script>)/g,
			(_, open: string, body: string, close: string, at: number) => {
				scripts += blank(source.slice(scripts.length, at + open.length)) + body;
				return blank(open + body + close);
			},
		);
	const found = [...template.matchAll(CAST)].map(({ index }) => template.slice(0, index).split("\n").length);
	return [...parsed(path, scripts), ...found].sort((a, b) => a - b);
}

function parsed(path: string, source: string): number[] {
	const typescript = /\.([mc]?ts|vue)$/.test(path);
	const { program } = parse(source, {
		sourceType: "module",
		sourceFilename: path,
		plugins: typescript ? ["typescript", "decorators"] : ["typescript", "decorators", "jsx"],
	});
	const lines: number[] = [];
	const visit = (node: unknown) => {
		if (!node || typeof node !== "object") return;
		if (Array.isArray(node)) {
			for (const child of node) visit(child);
			return;
		}
		const { type, expression, loc } = node as {
			type?: string;
			expression?: { type: string; typeAnnotation?: { type: string } };
			loc?: { start: { line: number } };
		};
		if (
			type === "TSAsExpression" &&
			expression?.type === "TSAsExpression" &&
			expression.typeAnnotation?.type === "TSUnknownKeyword"
		) {
			lines.push(loc?.start.line ?? 0);
		}
		for (const child of Object.values(node)) visit(child);
	};
	visit(program);
	return lines;
}

/** Every script in the checkout at `root` that Biome covers: those Git does not ignore, less biome.jsonc's exclusions. */
function covered(root: string): string[] {
	const config: { files: { includes: string[] } } = Bun.JSONC.parse(readFileSync(join(root, "biome.jsonc"), "utf8"));
	const excluded = config.files.includes
		.filter((pattern) => pattern.startsWith("!"))
		.map((pattern) => new Bun.Glob(pattern.replace(/^!+/, "")));
	const listed = Bun.spawnSync(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], {
		cwd: root,
	});
	if (!listed.success) throw new Error(`git ls-files failed: ${listed.stderr}`);
	return [...new Set(listed.stdout.toString().split("\0"))].filter((path) => {
		if (!SCRIPT.test(path)) return false;
		// An excluded directory excludes everything under it.
		const parts = path.split("/");
		const within = parts.map((_, i) => parts.slice(0, i + 1).join("/"));
		if (excluded.some((glob) => within.some((at) => glob.match(at)))) return false;
		// Biome skips symlinks, and Git still lists a file deleted from the working tree.
		return lstatSync(join(root, path), { throwIfNoEntry: false })?.isFile();
	});
}

/** Every violation in the checkout at `root`: a double cast in a file not on the list, or a stale line on it. */
export function check(root: string): string[] {
	const allowed = readFileSync(join(root, ALLOW), "utf8")
		.split("\n")
		.filter((line) => line && !line.startsWith("#"));
	const errors: string[] = [];
	if (allowed.some((path, i) => i > 0 && path <= (allowed[i - 1] as string))) {
		errors.push(`${ALLOW}: sort the paths and list each once`);
	}

	const files = covered(root);
	const casting = new Set<string>();
	const exempt = new Set(allowed);
	for (const path of files) {
		const lines = doubleCasts(path, readFileSync(join(root, path), "utf8"));
		if (lines.length) casting.add(path);
		if (!exempt.has(path)) errors.push(...lines.map((line) => `${path}:${line}: ${MESSAGE}`));
	}

	const known = new Set(files);
	for (const path of exempt) {
		if (!known.has(path)) errors.push(`${ALLOW}: ${path} is not a script Biome covers; remove its line`);
		else if (!casting.has(path)) errors.push(`${ALLOW}: ${path} no longer double-casts; remove its line`);
	}
	return errors;
}

if (import.meta.main) {
	const errors = check(resolve(import.meta.dir, "../.."));
	for (const error of errors) console.error(error);
	if (errors.length) process.exit(1);
}
