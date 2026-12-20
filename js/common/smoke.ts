import { execFileSync } from "node:child_process";
import { readdirSync, statSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join, resolve } from "node:path";

/** Exercise the installed tarballs outside the workspace, including every public entry point. */
export function smoke(cwd: string, candidates: { name: string; tarball: string; exports: string[] }[]) {
	const dependencies = Object.fromEntries(candidates.map(({ name, tarball }) => [name, `file:${tarball}`]));
	const overrides = Object.fromEntries(candidates.map(({ name }) => [name, `$${name}`]));
	const manifest = join(cwd, "package.json");
	writeFileSync(manifest, JSON.stringify({ private: true, type: "module", dependencies, overrides }));
	const options = { cwd, stdio: "inherit" as const };
	execFileSync("npm", ["install", "--ignore-scripts", "--no-audit", "--no-fund"], options);
	const imports = candidates.flatMap(({ name, exports }) =>
		exports.filter((key) => !key.endsWith(".css")).map((key) => name + key.slice(1)),
	);
	writeFileSync(
		join(cwd, "consumer.ts"),
		imports.map((spec, i) => `export * as entry${i} from "${spec}";`).join("\n"),
	);
	execFileSync(
		resolve("node_modules/.bin/tsc"),
		[
			"--module",
			"NodeNext",
			"--target",
			"esnext",
			"--strict",
			"--skipLibCheck",
			"false",
			"--noEmit",
			"consumer.ts",
		],
		options,
	);
	execFileSync(
		resolve("node_modules/.bin/esbuild"),
		["consumer.ts", "--bundle", "--format=esm", "--outfile=consumer.js"],
		options,
	);
	const consumer = createRequire(manifest);
	const files = readdirSync(join(cwd, "node_modules/@moq/libav"));
	for (const name of ["watch", "publish"]) {
		const assets = name === "watch" ? ["render-worklet.js"] : ["capture-worker.js", "capture-worklet.js"];
		for (const suffix of [".wasm.wasm", ".wasm.mjs"]) {
			const file = files.find((f) => f.endsWith(suffix));
			if (!file) throw new Error(`Missing libav ${suffix}`);
			assets.push(file);
		}
		for (const file of assets) {
			const spec = `@moq/${name}/assets/${file}`;
			if (!statSync(consumer.resolve(spec)).size) throw new Error(`Empty ${spec}`);
		}
	}
}
