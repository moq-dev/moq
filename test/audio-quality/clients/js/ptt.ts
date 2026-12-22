/**
 * Run 22 microphone presses through the real publisher, relay, and players: the watch element in
 * the same page, and the native `moq play` on its own session, writing `native.ndjson`.
 *
 * `--clip <file>` listens instead (`run.sh --listen`'s `ptt` row): the clip is the microphone,
 * pressed for 3 s and released for 1.5 s for `--duration` seconds, and both players are recorded as
 * `chromium-<clip>-48000-ptt` and, under `native.ts --record`, `native-<clip>-48000-ptt`. What the
 * publisher's encoder took in, placed on the media clock, is the reference, `reference-<clip>-48000-ptt`:
 * the presses and the voice gate's own silences are in it, so a listener compares like with like.
 *
 * @module
 */
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { basename, extname, join } from "node:path";
import { parseArgs } from "node:util";
import { worklet } from "@moq/common/vite-plugin-worklet";
import type { Page } from "playwright";
import { createServer } from "vite";
import { launch, sleep } from "../../../interop/clients/js/harness";
import type { measurement } from "./src/ptt";
import { type PcmLayout, PTT_RELEASE_MS, PTT_TALK_MS, RECORD_CHANNELS, type Sample } from "./src/schema";

const { values } = parseArgs({
	options: {
		relay: { type: "string" },
		moq: { type: "string" },
		out: { type: "string" },
		clip: { type: "string" },
		duration: { type: "string", default: "50" },
	},
});
const { moq, clip } = values;
if (!values.relay || !values.out || (!moq && !clip))
	throw new Error("usage: ptt.ts --relay URL --moq BIN --out DIR [--clip FILE [--duration S]]");
const relay: string = values.relay;
const out: string = values.out;
const durationMs = Number(values.duration) * 1000;
if (!Number.isFinite(durationMs) || durationMs <= 0) throw new Error(`--duration ${values.duration}`);

/** How long the native player gets to reach its session and first audio: the audio lane's budget. */
const STARTUP_MS = 20_000;
/** How long it gets to write its last sample and exit after Ctrl-C. */
const SHUTDOWN_MS = 10_000;
const metrics = join(out, "native.ndjson");
const nativeLog = join(out, "native.log");
const samples = (): Sample[] =>
	existsSync(metrics)
		? readFileSync(metrics, "utf8")
				.split("\n")
				.filter((line) => line.trim() !== "")
				.map((line) => JSON.parse(line) as Sample)
		: [];

// Chromium loops this tone as its microphone. Its default fake device has silent
// intervals of its own, which would make an audible onset ambiguous. The publisher's voice gate
// scores a steady tone as active, as libopus does, so it is sent.
const wav = Buffer.alloc(44 + 48_000 * 2);
wav.write("RIFF", 0);
wav.writeUInt32LE(wav.length - 8, 4);
wav.write("WAVEfmt ", 8);
wav.writeUInt32LE(16, 16);
wav.writeUInt16LE(1, 20);
wav.writeUInt16LE(1, 22);
wav.writeUInt32LE(48_000, 24);
wav.writeUInt32LE(96_000, 28);
wav.writeUInt16LE(2, 32);
wav.writeUInt16LE(16, 34);
wav.write("data", 36);
wav.writeUInt32LE(wav.length - 44, 40);
for (let i = 0; i < 48_000; i++) {
	wav.writeInt16LE(Math.round(8192 * Math.sin((2 * Math.PI * 440 * i) / 48_000)), 44 + i * 2);
}
let microphone = join(out, "tone.wav");
await Bun.write(microphone, wav);
// A clip plays as the microphone at the rate the publisher captures: mono 16-bit, which Chromium loops.
const name = clip ? basename(clip, extname(clip)) : undefined;
if (clip) {
	microphone = join(out, `${name}-microphone.wav`);
	const decoded = Bun.spawnSync(["ffmpeg", "-v", "error", "-y", "-i", clip, "-ac", "1", "-ar", "48000", microphone]);
	if (!decoded.success) throw new Error(`ffmpeg ${clip}: ${decoded.stderr.toString()}`);
}

const server = await createServer({
	configFile: false,
	root: import.meta.dir,
	plugins: [worklet()],
	server: { host: "127.0.0.1", port: 0 },
});
await server.listen();
let native: ReturnType<typeof Bun.spawn> | undefined;
const browser = await launch([
	"--autoplay-policy=no-user-gesture-required",
	"--use-fake-device-for-media-stream",
	"--use-fake-ui-for-media-stream",
	`--use-file-for-fake-audio-capture=${microphone}`,
]);
try {
	const page = await browser.newPage();
	const pageErrors: string[] = [];
	page.on("pageerror", (error) => pageErrors.push(String(error)));
	const query = new URLSearchParams({ relay, ...(clip ? { record: "true" } : {}) });
	await page.goto(`${server.resolvedUrls?.local[0]}ptt.html?${query}`);
	await page.waitForFunction(() => globalThis.ptt?.state().selected && globalThis.ptt.state().tapped, undefined, {
		timeout: 30_000,
	});
	const initial = await page.evaluate(() => globalThis.ptt.state());
	if (initial.publisher !== "webtransport" || initial.viewer !== "webtransport") throw new Error("not WebTransport");
	if (!initial.separate) throw new Error("the watcher shares the publisher's origin, bypassing the relay");
	// The native listener joins while the publisher talks, as the page's did, at the same fixed
	// delay, on a private null sink. It dials the relay with its certificate pinned by hash, so
	// nothing on TCP answers it there: the session is WebTransport or it fails.
	const hash = await fetch(new URL("/certificate.sha256", relay)).then((r) => {
		if (!r.ok) throw new Error(`certificate.sha256: ${r.status}`);
		return r.text();
	});
	const dial = new URL(relay);
	dial.protocol = "https:";
	if (clip && name) await listen(page, name, dial);
	else await measure(page, dial, hash.trim(), initial, pageErrors);
} finally {
	// The wrapper forwards it, so the player goes before its audio server.
	if (native && native.exitCode === null) native.kill("SIGTERM");
	await native?.exited;
	await browser.close();
	await server.close();
}

/** The 22-press latency measurement, on the tone. */
async function measure(
	page: Page,
	dial: URL,
	hash: string,
	initial: ReturnType<typeof globalThis.ptt.state>,
	pageErrors: string[],
): Promise<void> {
	if (!moq) throw new Error("the measurement needs --moq");
	native = Bun.spawn(
		[
			"python3",
			join(import.meta.dir, "../../../lib/pulse.py"),
			"--dir",
			join(out, "pulse"),
			"--",
			moq,
			"--connect",
			dial.toString(),
			"--connect-tls-fingerprint",
			hash,
			"--broadcast",
			"ptt.hang",
			"play",
			"--video",
			"off",
			"--delay",
			"300ms",
			"--metrics",
			metrics,
		],
		{ stdout: "inherit", stderr: Bun.file(nativeLog), env: { ...process.env, NO_COLOR: "1" } },
	);
	const deadline = Date.now() + STARTUP_MS;
	while (!samples().some((s) => s.stalled === false)) {
		if (native.exitCode !== null) throw new Error(`the native player exited ${native.exitCode} before first audio`);
		if (Date.now() >= deadline) throw new Error(`no native audio within ${STARTUP_MS / 1000}s`);
		await sleep(250);
	}
	await page.waitForTimeout(3000);
	await page.evaluate(() => globalThis.ptt.press(false));
	await page.waitForTimeout(5000);
	const held = await page.evaluate(() => globalThis.ptt.state());
	if (held.active || !held.config || held.config.enabled === false || held.selected !== initial.selected) {
		throw new Error("muting changed the rendition or the listener's selection");
	}
	// Tune-in can consume retained audio. Validate the tap on a fresh press only after the muted
	// listener keeps its subscription.
	await page.evaluate(() => globalThis.ptt.press(true));
	await page.waitForTimeout(3000);
	await page.evaluate(() => globalThis.ptt.press(false));
	await page.waitForTimeout(5000);
	const warmup = await page.evaluate(() => globalThis.ptt.result());
	await Bun.write(join(out, "warmup.json"), JSON.stringify({ browser: browser.version(), initial, held, ...warmup }));
	if (!warmup.audible.length) throw new Error("the tone never reached the output tap");
	await page.evaluate(() => globalThis.ptt.reset());
	for (let i = 0; i < 22; i++) {
		if (native.exitCode !== null) throw new Error(`the native player exited ${native.exitCode} mid-run`);
		await page.waitForTimeout(i < 8 ? 0 : i < 15 ? 5000 : 60_000);
		await page.evaluate(() => globalThis.ptt.press(true));
		await page.waitForTimeout(i % 2 === 0 ? 2000 : 3000);
		await page.evaluate(() => globalThis.ptt.press(false));
		console.log(`press ${i + 1}/22`);
		await Bun.write(join(out, "presses.json"), JSON.stringify(await page.evaluate(() => globalThis.ptt.result())));
	}
	await page.waitForTimeout(5000);
	const result: ReturnType<typeof measurement.result> = await page.evaluate(() => globalThis.ptt.result());
	const state = await page.evaluate(() => globalThis.ptt.state());
	await Bun.write(
		join(out, "presses.json"),
		JSON.stringify({ browser: browser.version(), ...result, state, pageErrors }),
	);
	if (pageErrors.length || result.errors.length || result.captureError || state.error)
		throw new Error("measurement failed; see presses.json");
	// Ctrl-C closes out the last gap and writes a final sample.
	native.kill("SIGINT");
	const exited = await Promise.race([native.exited, sleep(SHUTDOWN_MS).then(() => undefined)]);
	if (exited === undefined) throw new Error(`the native player ignored Ctrl-C for ${SHUTDOWN_MS / 1000}s`);
	if (exited !== 0) throw new Error(`the native player exited ${exited} on Ctrl-C; see ${nativeLog}`);
	const transport = readFileSync(nativeLog, "utf8").match(/ connected .*transport=(\S+)/)?.[1];
	if (transport !== "webtransport") throw new Error(`the native player negotiated ${transport ?? "nothing logged"}`);
}

/** The listening row: the clip pressed and released, both players and the publisher's input recorded. */
async function listen(page: Page, name: string, dial: URL): Promise<void> {
	const tag = (who: string) => `${who}-${name}-48000-ptt`;
	if (moq) {
		const player = tag("native");
		native = Bun.spawn(
			[
				"python3",
				join(import.meta.dir, "../../../lib/pulse.py"),
				"--dir",
				join(out, "pulse"),
				"--",
				"bun",
				join(import.meta.dir, "native.ts"),
				"--moq",
				moq,
				"--url",
				dial.toString(),
				"--fingerprint",
				new URL("/certificate.sha256", relay).toString(),
				"--broadcast",
				"ptt.hang",
				"--delay",
				"300ms",
				// Its window opens at its first audio, before the presses do, and outlasts them.
				"--duration",
				String((durationMs + 10_000) / 1000),
				"--tag",
				player,
				"--out",
				out,
				"--record",
			],
			{ stdout: "inherit", stderr: "inherit" },
		);
		const metrics = join(out, `${player}.ndjson`);
		const deadline = Date.now() + STARTUP_MS;
		const playing = () =>
			existsSync(metrics) &&
			readFileSync(metrics, "utf8")
				.split("\n")
				.some((line) => line.trim() !== "" && (JSON.parse(line) as Sample).stalled === false);
		while (!playing()) {
			if (native.exitCode !== null)
				throw new Error(`the native player exited ${native.exitCode} before first audio`);
			if (Date.now() >= deadline) throw new Error(`no native audio within ${STARTUP_MS / 1000}s`);
			await sleep(250);
		}
	}
	// Released, then pressed from a clean slate: what came before is the tune-in.
	await page.evaluate(() => globalThis.ptt.press(false));
	await page.waitForTimeout(2000);
	await page.evaluate(() => globalThis.ptt.reset());

	const output = join(out, `${tag("chromium")}.f32`);
	const notes: string[] = [];
	const inputs: { timestamp: number; rate: number; pcm: Float32Array }[] = [];
	let layout: PcmLayout | undefined;
	const drain = async () => {
		const recorded = await page.evaluate(() => globalThis.ptt.recorded());
		notes.push(...recorded.notes);
		if (recorded.output) {
			layout ??= { rate: recorded.output.rate, channels: RECORD_CHANNELS, frame: recorded.output.frame };
			appendFileSync(output, Buffer.from(recorded.output.pcm, "base64"));
		}
		for (const { timestamp, rate, pcm } of recorded.sent) {
			const bytes = Buffer.from(pcm, "base64");
			inputs.push({
				timestamp,
				rate,
				pcm: new Float32Array(bytes.buffer, bytes.byteOffset, bytes.byteLength / 4),
			});
		}
	};
	writeFileSync(output, "");
	const end = Date.now() + durationMs;
	while (Date.now() < end) {
		if (native && native.exitCode !== null) throw new Error(`the native player exited ${native.exitCode} mid-run`);
		await page.evaluate(() => globalThis.ptt.press(true));
		await page.waitForTimeout(PTT_TALK_MS);
		await page.evaluate(() => globalThis.ptt.press(false));
		await page.waitForTimeout(PTT_RELEASE_MS);
		await drain();
	}
	// The last release plays out.
	await page.waitForTimeout(2000);
	await drain();
	if (!layout) throw new Error("the output tap recorded nothing");
	writeFileSync(join(out, `${tag("chromium")}.pcm.json`), JSON.stringify(layout));
	const state = await page.evaluate(() => globalThis.ptt.state());
	writeFileSync(join(out, `${tag("chromium")}.page.json`), JSON.stringify({ state, notes }, null, 1));
	if (state.error) throw new Error(`the page failed: ${state.error}`);

	// The encoder's inputs on the media clock, from the first one: silence wherever none was sent.
	const first = inputs[0];
	if (!first) throw new Error("the publisher encoded nothing");
	const rate = first.rate;
	if (inputs.some((input) => input.rate !== rate)) throw new Error("the publisher's capture rate changed");
	const at = (timestamp: number) => Math.round(((timestamp - first.timestamp) * rate) / 1_000_000);
	const last = inputs.reduce((n, input) => Math.max(n, at(input.timestamp) + input.pcm.length / RECORD_CHANNELS), 0);
	const reference = new Float32Array(last * RECORD_CHANNELS);
	for (const input of inputs) reference.set(input.pcm, at(input.timestamp) * RECORD_CHANNELS);
	writeFileSync(join(out, `${tag("reference")}.f32`), new Uint8Array(reference.buffer));
	const sentLayout: PcmLayout = { rate, channels: RECORD_CHANNELS };
	writeFileSync(join(out, `${tag("reference")}.pcm.json`), JSON.stringify(sentLayout));

	if (native) {
		const exited = await native.exited;
		if (exited !== 0) throw new Error(`the native player exited ${exited}`);
	}
}
