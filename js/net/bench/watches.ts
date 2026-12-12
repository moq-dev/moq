/** Run with bun js/net/bench/watches.ts. Median of five fresh sessions after warmup. */
import { chromium } from "playwright";
import { ALPN_07 } from "../src/lite/version.ts";
import type { Case, Measure } from "./watches-browser.ts";

const build = await Bun.build({
	entrypoints: [`${import.meta.dir}/watches-browser.ts`],
	target: "browser",
	format: "iife",
});
if (!build.success) throw new AggregateError(build.logs, "browser benchmark failed to bundle");
const browser = await chromium.launch({ channel: "chromium", headless: true });
try {
	const page = await browser.newPage();
	const errors: Error[] = [];
	page.on("pageerror", (error) => errors.push(error));
	await page.route("https://bench.invalid/", (route) =>
		route.fulfill({ contentType: "text/html", body: "<!doctype html>" }),
	);
	await page.goto("https://bench.invalid/");
	await page.addScriptTag({ content: await build.outputs[0].text() });
	const run = (config: Case) =>
		page.evaluate((config) => (globalThis as unknown as { measure: Measure }).measure(config), config);
	console.log("protocol,shape,prefixes,readers_per_prefix,stream_bytes,simulated_40ms_rtt_ms,settle_ms");
	for (const prefixes of [1, 64, 1024]) {
		for (const shape of ["empty", "live", "parent"] as const) {
			for (const readers of shape === "empty" ? [1, 8, 32] : [1]) {
				const config = { shape, prefixes, readers };
				const { ms: simulated } = await run({ ...config, simulate: true });
				const { bytes } = await run(config);
				const samples: number[] = [];
				for (let i = 0; i < 5; i++) samples.push((await run(config)).ms);
				if (errors.length) throw new AggregateError(errors, "session failed");
				const median = samples.sort((a, b) => a - b)[2];
				console.log([ALPN_07, shape, prefixes, readers, bytes, simulated, median.toFixed(2)].join(","));
			}
		}
	}
} finally {
	await browser.close();
}
