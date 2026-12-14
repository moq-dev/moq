// A private workspace package ships inside each published package that imports it: Vite bundles
// its code and stylesheets, and `bundleDeclarations` emits its declarations to
// `<dist>/bundled/<dir>`, pointing each import of it in the package's declarations at that copy.
// The release build (`package.ts`) and the API report's baseline (`api.ts`) share it, so a
// baseline renders the declarations a release ships.

import { execFileSync, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { specifiers } from "./deps.ts";

/** The directory of workspace package `name`, beside the package in `dir`. */
export function workspaceDir(dir: string, name: string): string {
	return resolve(dir, "..", name.includes("/") ? name.split("/")[1] : name);
}

function files(dir: string): string[] {
	return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
		const path = join(dir, entry.name);
		return entry.isDirectory() ? files(path) : [path];
	});
}

/**
 * Emit the declarations of each private workspace package in `devDependencies` that the
 * declarations in `dist` import, for the package in `dir`, and point those imports at them.
 * `strict` fails on a type error; a baseline renders an already-checked commit, whose type errors
 * still emit, so it passes false.
 */
export function bundleDeclarations(
	dir: string,
	dist: string,
	devDependencies: Record<string, string> = {},
	strict = true,
) {
	for (const [name, version] of Object.entries(devDependencies)) {
		if (!version.startsWith("workspace:")) continue;
		const source = workspaceDir(dir, name);
		const bundled = JSON.parse(readFileSync(join(source, "package.json"), "utf8"));
		if (!bundled.private) continue;

		const imports = (file: string) =>
			specifiers(readFileSync(file, "utf8")).some((s) => s === name || s.startsWith(`${name}/`));
		const importers = files(dist).filter((file) => file.endsWith(".d.ts") && imports(file));
		if (importers.length === 0) continue;

		const out = join(dist, "bundled", relative(resolve(dir, ".."), source));
		console.log(`📎 Bundling the declarations of ${name} into ${relative(dirname(dist), out)}...`);
		const tsc = ["x", "--no-install", "tsc", "-p", join(source, "tsconfig.build.json"), "--outDir", out];
		if (strict) execFileSync(process.execPath, tsc, { cwd: dir, stdio: "inherit" });
		else spawnSync(process.execPath, tsc, { cwd: dir, stdio: "inherit" });
		const literal = new RegExp(`(["'])${name}(/[^"']*)?\\1`, "g");
		for (const file of importers) {
			const body = readFileSync(file, "utf8").replace(literal, (_, quote: string, subpath = "") => {
				const target = bundled.exports?.[`.${subpath}`];
				if (typeof target !== "string" || !target.endsWith(".ts")) {
					throw new Error(`${file}: imports ${name}${subpath}, which has no such code export`);
				}
				const code = target.replace(/^\.\/src/, ".").replace(/\.tsx?$/, ".js");
				// A failed emit (tolerated when not strict) must not leave an import of nothing.
				if (!existsSync(join(out, code.replace(/\.js$/, ".d.ts")))) {
					throw new Error(`${file}: ${name}${subpath} emitted no declarations under ${out}`);
				}
				// A module specifier separates with "/" on every platform, unlike a Windows path.
				const path = relative(dirname(file), join(out, code)).split(sep).join("/");
				return `${quote}${path.startsWith(".") ? path : `./${path}`}${quote}`;
			});
			writeFileSync(file, body);
		}
	}
}
