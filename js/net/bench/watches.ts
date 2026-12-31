/** Run with just js bench watches. Median of five fresh sessions after warmup. */
import { chromium } from "playwright";
import { ALPN_07 } from "../src/lite/version.ts";
import type { Case } from "./watches-browser.ts";

const build = await Bun.build({
	entrypoints: [`${import.meta.dir}/watches-browser.ts`],
	target: "browser",
	format: "iife",
});
if (!build.success) throw new AggregateError(build.logs, "browser benchmark failed to bundle");
const browser = await chromium.launch({
	channel: "chromium",
	headless: true,
	args: ["--enable-precise-memory-info", "--js-flags=--expose-gc"],
});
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
		page.evaluate((config) => {
			if (!globalThis.measureWatches) throw new Error("the watches page has not loaded");
			return globalThis.measureWatches(config);
		}, config);
	const cdp = await page.context().newCDPSession(page);
	await cdp.send("Performance.enable", { timeDomain: "threadTicks" });
	const cpu = async () => {
		const metric = (await cdp.send("Performance.getMetrics")).metrics.find((m) => m.name === "TaskDuration");
		if (!metric) throw new Error("missing Chromium task CPU time");
		return metric.value * 1000;
	};
	console.log(
		"protocol,shape,prefixes,readers_per_prefix,spacing_millis,announce_streams,wire_bytes,retained_bytes,first_result_ms,first_sync_ms,p95_sync_ms,max_sync_ms,simulated_ms,cpu_ms",
	);
	for (const prefixes of [1, 64, 1024]) {
		for (const shape of ["empty", "live", "parent"] as const) {
			for (const readers of [1, 8, 32]) {
				for (const spacing of prefixes === 1024 || readers === 32 ? [0] : [0, 10, 60]) {
					const config = { shape, prefixes, readers, spacing, sampleHeap: false };
					const result = await run({ ...config, sampleHeap: true });
					const samples: number[] = [];
					for (let attempts = 0; samples.length < 5 && attempts < 10; attempts++) {
						const start = await cpu();
						await run(config);
						const sample = (await cpu()) - start;
						if (sample >= 0) samples.push(sample);
					}
					if (errors.length) throw new AggregateError(errors, "session failed");
					if (samples.length < 5) throw new Error("Chromium TaskDuration counter reset too often");
					// Chromium's TaskDuration counter can reset between reads. Discard
					// regressed samples instead of recording a false CPU measurement.
					const median = samples.sort((a, b) => a - b)[2];
					console.log(
						[
							ALPN_07,
							shape,
							prefixes,
							readers,
							spacing,
							result.streams,
							result.bytes,
							result.retained,
							shape === "live" ? result.claims[0] : result.misses[0],
							result.sync[0],
							result.sync.sort((a, b) => a - b)[Math.ceil(result.sync.length * 0.95) - 1],
							Math.max(...result.sync),
							result.ms,
							median.toFixed(2),
						].join(","),
					);
				}
			}
		}
	}
} finally {
	await browser.close();
}
