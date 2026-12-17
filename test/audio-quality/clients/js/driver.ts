/**
 * Plays one matrix row in headless Chromium, and refuses a row whose numbers would mean something
 * other than what its key says.
 *
 * The page dials the shaper, which forwards UDP and nothing else. So the page's fetch of the
 * certificate hash is answered here with the relay's own (the certificate is pinned by hash, so
 * dialing another port needs nothing more), and a WebSocket fallback finds nobody listening: the
 * session is WebTransport through the shaper, or nothing.
 *
 *     bun driver.ts --url http://127.0.0.1:4501 --fingerprint http://127.0.0.1:4500/certificate.sha256 \
 *         --broadcast tone-opus.hang --page dist --delay auto --duration 60 \
 *         --tag chromium-opus-48000-mild --out <run dir>
 *
 * Writes `<tag>.ndjson` (the samples, appended as they are drained) and `<tag>.page.json` (the
 * environment, console notes, and voids). `--capture` also writes `<tag>.arrivals.ndjson`, with
 * frame arrivals on the samples' viewer clock. `--record` also writes `<tag>.f32`, the PCM the tap
 * heard (interleaved float32 at the context rate), and `<tag>.pcm.json`, its layout and first render
 * frame. `--mute <period>,<length>` mutes the player for `length` ms every `period` ms, from first
 * audio; `--bluetooth <ms>` adds that much output latency whenever it is unmuted, as a Bluetooth sink
 * waking (see `src/page.ts`). Exits nonzero when playback, capture, or a recording fails.
 *
 * @module
 */
import { appendFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import type { Page } from "playwright";
import { launch, sleep } from "../../../interop/clients/js/harness.ts";
import { type Arrival, type Environment, type PcmLayout, RECORD_CHANNELS, type Void } from "./src/schema.ts";

const { values } = parseArgs({
	options: {
		url: { type: "string" },
		fingerprint: { type: "string" },
		broadcast: { type: "string" },
		page: { type: "string" },
		delay: { type: "string", default: "auto" },
		duration: { type: "string", default: "60" },
		tag: { type: "string" },
		out: { type: "string" },
		capture: { type: "boolean", default: false },
		trace: { type: "boolean", default: false },
		record: { type: "boolean", default: false },
		mute: { type: "string" },
		bluetooth: { type: "string" },
	},
});

const { url, fingerprint, broadcast, page: pageDir, tag, out } = values;
const durationMs = Number.parseFloat(values.duration) * 1000;
if (
	!url ||
	!fingerprint ||
	!broadcast ||
	!pageDir ||
	!tag ||
	!out ||
	!Number.isFinite(durationMs) ||
	durationMs <= 0 ||
	(values.trace && !values.capture)
) {
	console.error(
		"usage: driver.ts --url U --fingerprint F --broadcast B --page DIR --tag T --out DIR [--delay auto] [--duration S>0] [--capture] [--trace]",
	);
	process.exit(2);
}

/**
 * How long the session and the first audio get, together, before the row is abandoned. It stays short
 * of the step profile's change at 30s, so a step row always measures audio from before the change.
 */
const STARTUP_MS = 20_000;
const startupDeadline = Date.now() + STARTUP_MS;
/** How often the probe is drained into the ndjson. */
const DRAIN_MS = 1000;

const hash = await fetch(fingerprint).then((r) => {
	if (!r.ok) throw new Error(`${fingerprint}: ${r.status}`);
	return r.text();
});

const root = resolve(pageDir);
const server = Bun.serve({
	port: 0,
	hostname: "127.0.0.1",
	async fetch(req) {
		const path = new URL(req.url).pathname.slice(1);
		const file = Bun.file(join(root, path || "index.html"));
		if (!(await file.exists())) return new Response("not found", { status: 404 });
		return new Response(file);
	},
});

const query = new URLSearchParams({
	url,
	broadcast,
	delay: values.delay,
	capture: String(values.capture),
	record: String(values.record),
	...(values.bluetooth ? { bluetooth: values.bluetooth } : {}),
});
const mute = values.mute?.split(",").map(Number);
if (mute && (mute.length !== 2 || !mute.every((n) => Number.isFinite(n) && n > 0) || mute[1] >= mute[0])) {
	console.error(`--mute takes <period ms>,<length ms> with length < period (got '${values.mute}')`);
	process.exit(2);
}
const bluetooth = values.bluetooth === undefined ? undefined : Number(values.bluetooth);
if (bluetooth !== undefined && (!mute || !Number.isFinite(bluetooth) || bluetooth <= 0)) {
	console.error(`--bluetooth takes a latency in ms > 0, with --mute (got '${values.bluetooth}')`);
	process.exit(2);
}
const pageUrl = `http://127.0.0.1:${server.port}/?${query}`;
console.log(`page: ${pageUrl}`);

const samplesFile = join(out, `${tag}.ndjson`);
const arrivalsFile = join(out, `${tag}.arrivals.ndjson`);
const pcmFile = join(out, `${tag}.f32`);
let recording = false;
// The output latency the page reported, across every sample.
const latencies = { low: Infinity, high: -Infinity };
const voids: Void[] = [];
const refuse = (assertion: string, detail: string) => {
	console.error(`void: ${assertion}: ${detail}`);
	voids.push({ assertion, detail });
};

/** Poll the page until `ready` returns a value, or throw naming what never happened. */
async function waitFor<T>(page: Page, what: string, ready: () => T | undefined): Promise<T> {
	while (Date.now() < startupDeadline) {
		const value = await page.evaluate(ready);
		if (value !== undefined && value !== null) return value;
		await sleep(200);
	}
	throw new Error(`${what} not within ${STARTUP_MS / 1000}s`);
}

const drain = async (page: Page) => {
	const error = await page.evaluate(() => globalThis.audioQuality.error());
	if (error) throw new Error(`arrival capture: ${error}`);
	const samples = await page.evaluate(() => globalThis.audioQuality.drain());
	for (const { outputLatency } of samples) {
		if (outputLatency === undefined) continue;
		latencies.low = Math.min(latencies.low, outputLatency);
		latencies.high = Math.max(latencies.high, outputLatency);
	}
	if (samples.length > 0) appendFileSync(samplesFile, `${samples.map((s) => JSON.stringify(s)).join("\n")}\n`);
	if (values.capture) {
		const arrivals: Arrival[] = await page.evaluate(() => globalThis.audioQuality.arrivals());
		if (arrivals.length > 0) appendFileSync(arrivalsFile, `${arrivals.map((a) => JSON.stringify(a)).join("\n")}\n`);
	}
	if (values.record) {
		const recorded = await page.evaluate(() => globalThis.audioQuality.recorded());
		if (recorded) {
			if (!recording) {
				recording = true;
				const layout: PcmLayout = { rate: recorded.rate, channels: RECORD_CHANNELS, frame: recorded.frame };
				await Bun.write(join(out, `${tag}.pcm.json`), JSON.stringify(layout));
			}
			appendFileSync(pcmFile, Buffer.from(recorded.pcm, "base64"));
		}
	}
};

// No fake devices: nothing here captures. The autoplay flag stands in for the click a viewer makes.
const browser = await launch(["--autoplay-policy=no-user-gesture-required"]);
let environment: Environment | undefined;
let notes: string[] = [];
let failed = false;
let finishTrace: (() => Promise<void>) | undefined;
try {
	const page = await browser.newPage();
	if (values.capture) {
		await page.addInitScript(() => {
			const tasks: { at: number; duration: number }[] = [];
			Object.defineProperty(globalThis, "audioQualityLongTasks", { value: tasks });
			new PerformanceObserver((entries) => {
				for (const task of entries.getEntries()) tasks.push({ at: task.startTime, duration: task.duration });
			}).observe({ type: "longtask", buffered: true });
		});
	}
	if (values.trace) {
		const session = await page.context().newCDPSession(page);
		await session.send("Profiler.enable");
		await session.send("Profiler.start");
		const events: unknown[] = [];
		session.on("Tracing.dataCollected", (event: { value: unknown[] }) => events.push(...event.value));
		const complete = new Promise<void>((resolve) => session.once("Tracing.tracingComplete", () => resolve()));
		await session.send("Tracing.start", {
			categories: "disabled-by-default-v8.gc,blink.user_timing",
			transferMode: "ReportEvents",
		});
		finishTrace = async () => {
			finishTrace = undefined;
			await session.send("Tracing.end");
			await complete;
			const { profile } = await session.send("Profiler.stop");
			await Bun.write(join(out, `${tag}.profile.json`), JSON.stringify(profile));
			await Bun.write(join(out, `${tag}.trace.json`), JSON.stringify({ traceEvents: events }));
			await session.detach();
		};
	}

	page.on("pageerror", (error) => console.error(`[page error] ${error.message}`));
	await page.route(new URL("/certificate.sha256", url).href, (route) =>
		route.fulfill({ body: hash, headers: { "access-control-allow-origin": "*" } }),
	);
	await page.goto(pageUrl, { waitUntil: "load" });

	environment = await waitFor(page, "session", () => {
		const env = globalThis.audioQuality?.environment();
		return env?.transport ? env : undefined;
	});
	if (environment.transport !== "webtransport") {
		refuse("transport", `negotiated ${environment.transport}, which never crosses the UDP shaper`);
	}

	// The row's duration is audio played, not startup: the window starts once the ring does.
	await waitFor(page, "first audio", () => globalThis.audioQuality.playing() || undefined);

	const start = Date.now();
	const end = start + durationMs;
	// Each mute toggles on the page's clock as the drain loop passes it: a few ms late is no matter.
	let muted = false;
	while (Date.now() < end) {
		const step = mute ? Math.min(DRAIN_MS, 100) : DRAIN_MS;
		await sleep(Math.min(step, end - Date.now()));
		if (mute) {
			const want = (Date.now() - start) % mute[0] >= mute[0] - mute[1];
			if (want !== muted) {
				muted = want;
				await page.evaluate((m) => globalThis.audioQuality.mute(m), muted);
			}
		}
		await drain(page);
	}
	// A run that ends inside a gap still counts it.
	await page.evaluate(() => globalThis.audioQuality.finish());
	await drain(page);
	// The context rate is only known once the graph exists, which is after the catalog.
	environment = (await page.evaluate(() => globalThis.audioQuality.environment())) ?? environment;
	notes = await page.evaluate(() => globalThis.audioQuality.notes());
	if (values.capture) {
		const tasks = await page.evaluate(
			() =>
				(globalThis as typeof globalThis & { audioQualityLongTasks: { at: number; duration: number }[] })
					.audioQualityLongTasks,
		);
		await Bun.write(join(out, `${tag}.longtasks.json`), JSON.stringify(tasks));
	}
	if (values.record && !recording) throw new Error("the output tap recorded nothing");
	// The player reads the same latency the samples do: a simulation it never saw changed nothing.
	if (bluetooth !== undefined && !(latencies.high >= bluetooth && latencies.low < bluetooth)) {
		throw new Error(
			`the simulated Bluetooth latency never reached the player (output latency ${latencies.low}-${latencies.high} ms)`,
		);
	}
	await finishTrace?.();
	await page.close();
} catch (err) {
	failed = true;
	refuse("driver", err instanceof Error ? err.message : String(err));
} finally {
	try {
		await finishTrace?.();
	} catch (error) {
		failed = true;
		refuse("trace", error instanceof Error ? error.message : String(error));
	}
	await browser.close().catch(() => {});
	server.stop(true);
}

await Bun.write(join(out, `${tag}.page.json`), JSON.stringify({ environment, notes, voids }, null, 1));
process.exit(failed ? 1 : 0);
