/** Run with just js bench initial-listing. Trace only receipt through sync on a fresh page. */
import { chromium } from "playwright";
import type { prepare } from "./initial-listing-browser.ts";

interface Event {
	name: string;
	pid: number;
	tid: number;
	dur: number;
	args: { microtask_count?: number; data?: { lineNumber: number } };
}

const build = await Bun.build({ entrypoints: [`${import.meta.dir}/initial-listing-browser.ts`], target: "browser" });
if (!build.success) throw new AggregateError(build.logs, "browser benchmark failed to bundle");
const script = await build.outputs[0].text();
const lines = script.split("\n");
const browser = await chromium.launch({ channel: "chromium", headless: true });
try {
	console.log("paths,microtask_items,signal_flush_items,longest_task_ms,total_ms");
	for (const count of [1000, 10000]) {
		const page = await browser.newPage();
		const errors: Error[] = [];
		page.on("pageerror", (error) => errors.push(error));
		const bench = await page.evaluateHandle(
			async ({ script, count }) => {
				console.debug = () => {};
				const url = URL.createObjectURL(new Blob([script], { type: "text/javascript" }));
				const module: { prepare: typeof prepare } = await import(url);
				URL.revokeObjectURL(url);
				return module.prepare(count);
			},
			{ script, count },
		);
		const cdp = await page.context().newCDPSession(page);
		const events: Event[] = [];
		cdp.on("Tracing.dataCollected", ({ value }) => events.push(...(value as unknown as Event[])));
		await cdp.send("Tracing.start", {
			categories: "blink.user_timing,devtools.timeline,v8.execute,disabled-by-default-devtools.timeline,toplevel",
		});
		const ms = await bench.evaluate(async (bench) => {
			performance.mark("initial-listing");
			return (await bench.run()).ms;
		});
		const done = new Promise((resolve) => cdp.once("Tracing.tracingComplete", resolve));
		await cdp.send("Tracing.end");
		await done;
		await bench.evaluate((bench) => bench.close());
		await page.close();
		if (errors.length) throw new AggregateError(errors, "listing failed");
		// The trace can include spare renderers alongside the page running the listing.
		const main = events.find((e) => e.name === "initial-listing");
		if (!main) throw new Error("missing listing marker");
		let microtasks = 0;
		let flushes = 0;
		let longest = 0;
		for (const event of events) {
			if (event.pid !== main.pid || event.tid !== main.tid) continue;
			if (event.name === "RunMicrotasks") microtasks += event.args.microtask_count ?? 0;
			if (event.name === "RunTask" && event.dur > longest) longest = event.dur;
			if (
				event.name === "FunctionCall" &&
				event.args.data &&
				lines[event.args.data.lineNumber - 1]?.includes("this.#flush()")
			)
				flushes++;
		}
		if (!microtasks || !longest) throw new Error("missing Chromium trace events");
		console.log([count, microtasks, flushes, longest / 1000, ms.toFixed(2)].join(","));
		process.stderr.write(`${count} paths: ${Math.round((count * 1000) / ms)} paths/s, ${errors.length} errors\n`);
	}
} finally {
	await browser.close();
}
