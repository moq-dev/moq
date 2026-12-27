// Keep shrinking exceptions outside biome.jsonc so removing one doesn't invalidate the whole workspace.
import { lstatSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parse } from "@babel/parser";
import { type Node, traverseFast } from "@babel/types";

const SCRIPT = /\.([mc]?[jt]sx?|vue)$/;

export function splitVue(source: string) {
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
	return { scripts, template };
}

/** The 1-based lines of matching syntax nodes, ignoring comments and string contents. */
export function matchingLines(path: string, source: string, matches: (node: Node) => boolean): number[] {
	const typescript = /\.([mc]?ts|vue)$/.test(path);
	const { program } = parse(source, {
		sourceType: "module",
		sourceFilename: path,
		plugins: typescript ? ["typescript", "decorators"] : ["typescript", "decorators", "jsx"],
	});
	const lines: number[] = [];
	traverseFast(program, (node) => {
		if (node.loc && matches(node)) lines.push(node.loc.start.line);
	});
	return lines;
}

/** Every script in the checkout at `root` that Biome covers: those Git does not ignore, less biome.jsonc's exclusions. */
function covered(root: string, include?: Rule["include"]): string[] {
	const config: { files: { includes: string[] } } = Bun.JSONC.parse(readFileSync(join(root, "biome.jsonc"), "utf8"));
	const excluded = config.files.includes
		.filter((pattern) => pattern.startsWith("!"))
		.map((pattern) => new Bun.Glob(pattern.replace(/^!+/, "")));
	const listed = Bun.spawnSync(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], {
		cwd: root,
	});
	if (!listed.success) throw new Error(`git ls-files failed: ${listed.stderr}`);
	return [...new Set(listed.stdout.toString().split("\0"))].filter((path) => {
		if (!SCRIPT.test(path) || (include && !include(path))) return false;
		// An excluded directory excludes everything under it.
		const parts = path.split("/");
		const within = parts.map((_, i) => parts.slice(0, i + 1).join("/"));
		if (excluded.some((glob) => within.some((at) => glob.match(at)))) return false;
		// Biome skips symlinks, and Git still lists a file deleted from the working tree.
		return lstatSync(join(root, path), { throwIfNoEntry: false })?.isFile();
	});
}

type Rule = {
	allow: string;
	include?: (path: string) => boolean;
	find: (path: string, source: string) => number[];
	message: string;
	stale: string;
};

/** A file can stay on the sorted list only while it still has a match. */
export function ratchet(root: string, rule: Rule): string[] {
	const allowed = readFileSync(join(root, rule.allow), "utf8")
		.split(/\r?\n/)
		.filter((line) => line && !line.startsWith("#"));
	const errors: string[] = [];
	if (allowed.some((path, i) => i > 0 && path <= allowed[i - 1])) {
		errors.push(`${rule.allow}: sort the paths and list each once`);
	}

	const exempt = new Set(allowed);
	for (const path of covered(root, rule.include)) {
		const lines = rule.find(path, readFileSync(join(root, path), "utf8"));
		if (exempt.delete(path)) {
			if (!lines.length) errors.push(`${rule.allow}: ${path} ${rule.stale}; remove its line`);
		} else {
			for (const line of lines) errors.push(`${path}:${line}: ${rule.message}`);
		}
	}
	for (const path of exempt) errors.push(`${rule.allow}: ${path} is outside the check; remove its line`);
	return errors;
}

export function run(check: (root: string) => string[]) {
	const errors = check(resolve(import.meta.dir, "../.."));
	for (const error of errors) console.error(error);
	if (errors.length) process.exit(1);
}
