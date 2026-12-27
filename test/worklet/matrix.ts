// Checks that `?worklet` output survives consumer bundlers: `just js worklet-matrix`, nightly.
//
// Builds a library around the real render worklet, capture worklet, and capture worker, installs it
// into an app, bundles the app with each bundler, and loads every script in Chromium. Default mode
// uses blob: URLs with no CSP, where a libav polyfill left unhosted, wholly or in part, must say how to host it. Hosted modes serve each package's assets from its own directory under a
// strict CSP, and the libav polyfill loads its worker and wasm from watch's or publish's. A control run
// of blob: URLs under that CSP must fail, proving the CSP applies. The bundlers are pinned in this package's manifest, so the
// lockfile decides their versions.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { libav as libavPlugin } from "@moq/common/vite-plugin-libav";
import { worklet } from "@moq/common/vite-plugin-worklet";
import { chromium } from "playwright";
import { build } from "vite";

const root = mkdtempSync(join(tmpdir(), "worklet-matrix-"));
const js = resolve(import.meta.dir, "../../js");
const lib = join(root, "node_modules/worklet-lib");
const webpack = Bun.resolveSync("webpack-cli/bin/cli.js", import.meta.dir);
const esbuild = Bun.resolveSync("esbuild/bin/esbuild", import.meta.dir);
const libav = ["@moq/libav", "@kixelated/libavjs-webcodecs-polyfill"];

const run = (cmd: string[]) => {
	const result = Bun.spawnSync(cmd, { cwd: root, stdout: "pipe", stderr: "pipe" });
	if (result.exitCode !== 0) throw new Error(`${cmd.join(" ")}: ${result.stderr.toString()}`);
};

const page = (script: string, module: boolean) =>
	`<!doctype html><script${module ? ' type="module"' : ""} src="${script}"></script>`;

try {
	writeFileSync(join(root, "package.json"), JSON.stringify({ private: true, type: "module" }));

	writeFileSync(
		join(root, "lib.js"),
		[
			`export { default as render } from "${js}/watch/src/audio/render-worklet.ts?worklet";`,
			`export { default as capture } from "${js}/publish/src/audio/capture-worklet.ts?worklet";`,
			`export { default as worker } from "${js}/publish/src/video/capture-worker.ts?worklet";`,
			`export { assets as watchAssets, hosted as watchHosted } from "${js}/watch/src/assets.ts";`,
			`export { assets as publishAssets, hosted as publishHosted } from "${js}/publish/src/assets.ts";`,
			`export { polyfill } from "${js}/browser/src/libav.ts";`,
		].join("\n"),
	);
	for (const name of libav) {
		mkdirSync(dirname(join(root, "node_modules", name)), { recursive: true });
		symlinkSync(dirname(Bun.resolveSync(`${name}/package.json`, js)), join(root, "node_modules", name));
	}
	await build({
		configFile: false,
		root,
		logLevel: "silent",
		plugins: [worklet(), libavPlugin()],
		build: {
			outDir: lib,
			lib: { entry: join(root, "lib.js"), formats: ["es"], fileName: "index" },
			// Published packages leave these to the app's bundler, as @moq/watch's and @moq/publish's dependencies.
			rolldownOptions: { external: [...libav] },
		},
	});
	// Check the completed Vite build before consumer bundlers or Chromium can spawn children.
	const children = spawnSync("pgrep", ["-l", "-P", String(process.pid)], { encoding: "utf8" });
	assert.equal(children.status, 1, children.error?.message ?? (children.stdout || children.stderr));
	const wasm = readdirSync(join(js, "libav/dist")).filter((name) => name.includes(".wasm."));
	assert.equal(wasm.length, 2);
	assert.deepEqual(
		readdirSync(join(lib, "assets")).sort(),
		["capture-worker.js", "capture-worklet.js", "render-worklet.js", ...wasm].sort(),
	);
	const chunks = readdirSync(lib)
		.filter((name) => name.endsWith(".js"))
		.map((name) => ({ name, code: readFileSync(join(lib, name), "utf8") }));
	for (const { code } of chunks) assert.ok(!code.includes("import.meta.url"));
	const blobs = chunks.filter(({ code }) => code.includes("createObjectURL"));
	assert.equal(blobs.length, 3);
	const entry = chunks
		.filter((chunk) => !blobs.includes(chunk))
		.map(({ code }) => code)
		.join("\n");
	for (const { name } of blobs) assert.ok(entry.includes(`import("./${name}")`));
	for (const name of ["render-worklet", "capture-worklet", "capture-worker"])
		assert.ok(entry.includes(`new URL("${name}.js", `));
	console.log("library build: lazy blobs, hosted assets, no child process");
	writeFileSync(
		join(lib, "package.json"),
		JSON.stringify({ name: "worklet-lib", type: "module", exports: "./index.js" }),
	);

	writeFileSync(
		join(root, "main.js"),
		`import { render, capture, worker, watchAssets, watchHosted, publishAssets, publishHosted, polyfill } from "worklet-lib";
const query = new URLSearchParams(location.search);
if (query.has("hosted")) {
	watchAssets("/watch/");
	publishAssets("/publish/");
}
if (query.has("partial")) watchAssets("/partial/");
window.result = (async () => {
	const context = new AudioContext();
	try {
		await context.audioWorklet.addModule(await render(watchHosted.url));
		await context.audioWorklet.addModule(await capture(publishHosted.url));
		new AudioWorkletNode(context, "render");
		new AudioWorkletNode(context, "capture", { numberOfOutputs: 0 });
		const spawned = new Worker(await worker(publishHosted.url));
		const ready = await new Promise((resolve, reject) => {
			spawned.onmessage = (event) => resolve(event.data.type);
			spawned.onerror = () => reject(new Error("capture worker failed to load"));
		});
		spawned.terminate();
		if (ready !== "ready") return ready;
		if (query.has("libav")) {
			// Bundlers move the libav module away from its worker and wasm, so only hosted mode finds them.
			delete window.AudioDecoder;
			delete window.AudioEncoder;
			const hosted = query.get("libav") === "publish" ? publishHosted : watchHosted;
			if (!(await polyfill(hosted.url))) return "libav polyfill failed";
		}
		return "ok";
	} catch (error) {
		return String(error);
	} finally {
		await context.close();
	}
})();
`,
	);
	writeFileSync(join(root, "index.html"), page("./main.js", true));

	const bundlers: Record<string, () => Promise<void> | void> = {
		vite: () =>
			build({ configFile: false, root, logLevel: "silent", build: { outDir: "out/vite" } }).then(() => {}),
		webpack: () => {
			run([webpack, "--mode", "production", "--entry", "./main.js", "-o", "out/webpack"]);
			writeFileSync(join(root, "out/webpack/index.html"), page("./main.js", false));
		},
		"esbuild iife": () => {
			run([esbuild, "main.js", "--bundle", "--format=iife", "--outdir=out/esbuild iife"]);
			writeFileSync(join(root, "out/esbuild iife/index.html"), page("./main.js", false));
		},
		bun: () => {
			run(["bun", "build", "main.js", "--outdir", "out/bun", "--target", "browser"]);
			writeFileSync(join(root, "out/bun/index.html"), page("./main.js", true));
		},
	};

	const browser = await chromium.launch();
	let failed = false;
	try {
		for (const [name, bundle] of Object.entries(bundlers)) {
			await bundle();
			const out = join(root, "out", name);
			// Each package's assets/ in its own directory, as @moq/watch and @moq/publish ship them.
			for (const [dir, files] of [
				["watch", ["render-worklet.js", ...wasm]],
				["publish", ["capture-worklet.js", "capture-worker.js", ...wasm]],
				// Missing only the WebAssembly, which libav's worker loads after starting.
				["partial", ["render-worklet.js", ...wasm.filter((name) => name.endsWith(".mjs"))]],
			] as const) {
				mkdirSync(join(out, dir));
				for (const name of files) cpSync(join(lib, "assets", name), join(out, dir, name));
			}

			const server = Bun.serve({
				port: 0,
				async fetch(request) {
					const url = new URL(request.url);
					const file = Bun.file(join(out, url.pathname === "/" ? "index.html" : url.pathname));
					if (!(await file.exists())) return new Response(null, { status: 404 });
					// Only the document's CSP governs its scripts, workers, and worklets.
					const headers = new Headers();
					if (url.searchParams.has("csp"))
						headers.set(
							"Content-Security-Policy",
							"script-src 'self' 'wasm-unsafe-eval'; worker-src 'self'",
						);
					return new Response(file, { headers });
				},
			});
			try {
				for (const [mode, query, expected] of [
					["default", "", true],
					["hosted, watch libav", "?hosted&libav=watch&csp", true],
					["hosted, publish libav", "?hosted&libav=publish&csp", true],
					["unhosted libav", "?libav=watch", "Watch.assets("],
					["partial libav", "?partial&libav=watch", "audio fallback from http://"],
					["control", "?csp", false],
				] as const) {
					const tab = await browser.newPage();
					await tab.goto(`http://localhost:${server.port}/${query}`);
					const result = await tab
						.waitForFunction(() => (window as unknown as { result?: Promise<string> }).result, null, {
							timeout: 10_000,
						})
						.then((handle) => handle.jsonValue())
						.catch((error) => String(error));
					await tab.close();
					failed ||=
						typeof expected === "string" ? !result?.includes(expected) : (result === "ok") !== expected;
					console.log(`${name.padEnd(13)} ${mode.padEnd(22)} ${result}`);
				}
			} finally {
				server.stop(true);
			}
		}
	} finally {
		await browser.close();
	}
	if (failed) process.exitCode = 1;
} finally {
	rmSync(root, { recursive: true, force: true });
}
