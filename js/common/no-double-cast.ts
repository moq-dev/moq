// Keeps the no-double-cast exclusion list in biome.jsonc shrinking: every excluded path must name one
// existing file, sorted, that still double-casts outside comment lines. A file whose last cast goes fails
// here until its line goes too, so the rule guards it from then on. `just biome` runs this.

import { existsSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";

const root = resolve(import.meta.dir, "..", "..");
const PLUGIN = "./js/common/no-double-cast.grit";
const CAST = /\bas\s+unknown\s+as\b/;
// A cast mentioned only on a comment line no longer needs the exclusion.
const COMMENT = /^\s*(\/\/|\/?\*).*$/gm;

type Override = { includes?: string[]; plugins?: string[] };
const config: { overrides: Override[] } = Bun.JSONC.parse(readFileSync(join(root, "biome.jsonc"), "utf8"));

const errors: string[] = [];
const overrides = config.overrides.filter((override) => override.plugins?.includes(PLUGIN));
if (overrides.length !== 1) throw new Error(`biome.jsonc: expected one override using ${PLUGIN}`);
const [first, ...globs] = overrides[0].includes ?? [];
if (first !== "**") errors.push(`biome.jsonc: the ${PLUGIN} override must start from "**"`);

const paths: string[] = [];
for (const glob of globs) {
	if (!glob.startsWith("!") || glob.includes("*")) {
		errors.push(`biome.jsonc: ${glob} must exclude one file`);
		continue;
	}
	paths.push(glob.slice(1));
}
if (paths.join("\n") !== paths.toSorted().join("\n")) errors.push("biome.jsonc: sort the double-cast exclusions");

for (const path of paths) {
	const file = join(root, path);
	if (!existsSync(file)) errors.push(`biome.jsonc: ${path} no longer exists; remove its exclusion`);
	else if (!CAST.test(readFileSync(file, "utf8").replace(COMMENT, "")))
		errors.push(`biome.jsonc: ${path} no longer double-casts; remove its exclusion`);
}

if (errors.length) {
	for (const error of errors) console.error(error);
	process.exit(1);
}
