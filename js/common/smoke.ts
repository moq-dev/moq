import { execFileSync } from "node:child_process";
import { readdirSync, statSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join, resolve } from "node:path";

/** Packages documented to run on Node, Bun, and Deno, so their declarations may not need the DOM. */
const SERVER = ["auth", "clock", "hang", "json", "msf", "net", "qmux", "signals"].map((name) => `@moq/${name}`);

/** Exercise the installed tarballs outside the workspace, including every public entry point. */
export function smoke(cwd: string, candidates: { name: string; tarball: string; exports: string[] }[]) {
	const dependencies = Object.fromEntries(candidates.map(({ name, tarball }) => [name, `file:${tarball}`]));
	const overrides = Object.fromEntries(candidates.map(({ name }) => [name, `$${name}`]));
	const manifest = join(cwd, "package.json");
	writeFileSync(manifest, JSON.stringify({ private: true, type: "module", dependencies, overrides }));
	const options = { cwd, stdio: "inherit" as const };
	execFileSync("npm", ["install", "--ignore-scripts", "--no-audit", "--no-fund"], options);
	const missing = SERVER.filter((server) => !candidates.some(({ name }) => name === server));
	if (missing.length) throw new Error(`Missing server packages: ${missing.join(", ")}`);
	const consume = (file: string, packages: typeof candidates, flags: string[], extra: string[] = []) => {
		const imports = packages.flatMap(({ name, exports }) =>
			exports.filter((key) => !key.endsWith(".css")).map((key) => name + key.slice(1)),
		);
		writeFileSync(
			join(cwd, file),
			[...imports.map((spec, i) => `export * as entry${i} from "${spec}";`), ...extra].join("\n"),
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
				...flags,
				file,
			],
			options,
		);
	};
	consume("consumer.ts", candidates, []);
	// A server project, such as one extending `@tsconfig/node22`, has its runtime's globals and no DOM.
	for (const types of ["node", "bun"]) {
		consume(
			"server.ts",
			candidates.filter(({ name }) => SERVER.includes(name)),
			["--lib", "ESNext", "--types", types, "--typeRoots", resolve("node_modules/@types")],
			[
				'import { Session } from "@moq/qmux";',
				"export const accept = (socket: WebSocket) => Session.accept(socket);",
				'import { Connection } from "@moq/net";',
				"export const connect = (transport: Session, url: URL) => Connection.connect({ transport, url });",
			],
		);
	}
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
