/**
 * Drives a headless Chromium against the vite-built page (see `serve`) for the interop matrix. publish
 * streams the picture and tone decoded from `--media`, looping, until killed; subscribe verifies,
 * once per `--codecs` audio rendition with the player pinned to it, rendered playback, that each
 * audio channel the player outputs carries its `--tone`, and pause/resume.
 *
 * The runner observes this broadcast's announcement at the relay before starting subscribers.
 *
 *     bun driver.ts publish   --url http://127.0.0.1:4443 --broadcast b.hang --media tone.mov [--version V]
 *     bun driver.ts subscribe --url http://127.0.0.1:4443 --broadcast b.hang --timeout 20 --tone 440,660 \
 *         --codecs opus,mp4a [--version V]
 *
 * `--version` makes the element offer that protocol version alone.
 *
 * @module
 */
import { createReadStream } from "node:fs";
import { createInterface } from "node:readline/promises";
import { parseArgs } from "node:util";
import type { Page } from "playwright";
import {
	type BrowserErrors,
	Failure,
	finishTraces,
	launch,
	open,
	pageUrl,
	pause,
	readPlayerState,
	SELECTORS,
	serve,
	throwPageErrors,
	waitForReport,
	waitForState,
	waitForWatch,
} from "./harness";
import { audioPlays, FINISH_EVENT, RESOURCES_EVENT, type Resources, type Sample, TONE_CHECK } from "./src/contract";
import type { FinishState } from "./src/finish";
import { ToneCheck } from "./tone";

/** Remove the page's players, which closes their sessions, and wait until every transport has. */
async function closeSessions(page: Page): Promise<void> {
	const removed = await page
		.evaluate(() => {
			const players = document.querySelectorAll("moq-watch, moq-publish");
			for (const el of players) el.remove();
			return players.length;
		})
		.catch(() => 0);
	if (!removed) return;
	await waitForReport<Resources>(page, undefined, RESOURCES_EVENT, {
		deadline: Date.now() + 5000,
		description: "session close after player removal",
		predicate: (state) => state.transports === 0,
	}).catch((err) => console.error(err));
}

const { positionals, values } = parseArgs({
	allowPositionals: true,
	options: {
		url: { type: "string" },
		broadcast: { type: "string" },
		version: { type: "string" },
		finish: { type: "boolean", default: false },
		"finish-ack": { type: "string" },
		frames: { type: "string", default: "10" },
		timeout: { type: "string", default: "20" },
		media: { type: "string" },
		tone: { type: "string" },
		codecs: { type: "string" },
	},
});

const role = positionals[0];
const url = values.url;
const broadcast = values.broadcast;
const timeoutMs = Number.parseFloat(values.timeout ?? "20") * 1000;
const finishing = values.finish || values["finish-ack"] !== undefined;
const media = values.media;
const tones = (values.tone ?? "").split(",").filter(Boolean).map(Number);
// Each audio rendition by codec: the catalog's up to its first `.`.
const codecs = (values.codecs ?? "").split(",").filter(Boolean);
if (
	(role !== "publish" && role !== "subscribe") ||
	!url ||
	!broadcast ||
	!Number.isFinite(timeoutMs) ||
	timeoutMs <= 0 ||
	(!finishing && role === "publish" && !media) ||
	(!finishing && role === "subscribe" && (!tones.length || tones.some((hz) => !(hz > 0)) || !codecs.length))
) {
	console.error(
		"usage: driver.ts publish --url U --broadcast B (--media FILE | --finish-ack FIFO) | subscribe --url U --broadcast B (--tone HZ,... --codecs CODEC,... | --finish [--frames N]) [--version V] [--timeout S>0]",
	);
	process.exit(2);
}

const PAUSE_STABILITY_MS = 750;

async function waitForStablePause(page: Page, errors: BrowserErrors, deadline: number): Promise<Sample> {
	let previous = await readPlayerState(page);
	let stableSince = Date.now();
	return waitForState(page, errors, {
		deadline,
		description: "playback to stop after pause",
		predicate: (current) => {
			const stable =
				current.videoFrames === previous.videoFrames &&
				current.videoTimestamp === previous.videoTimestamp &&
				current.audioBytes === previous.audioBytes;
			if (!stable) stableSince = Date.now();
			previous = current;
			return stable && Date.now() - stableSince >= PAUSE_STABILITY_MS;
		},
	});
}

// The page fetches the publisher's file from here.
const MEDIA_PATH = "/interop-media";
const server = serve(media ? { [MEDIA_PATH]: media } : {});
const browser = await launch(["--autoplay-policy=no-user-gesture-required"]);

/**
 * Play the broadcast in a page of its own, pinned to its `codec` audio rendition: rendered video, the
 * tone on every channel, then pause and resume. False when the tone check fails, which it reports
 * with the `audio check failed` marker the harness reads; any other failure throws.
 */
async function watch(codec: string): Promise<boolean> {
	const [page, errors] = await open(
		browser,
		pageUrl(server.origin, "subscribe", {
			url: url as string,
			broadcast: broadcast as string,
			...(values.version ? { versions: values.version } : {}),
			tone: tones.join(","),
			codec,
		}),
		`subscribe ${codec}`,
		true,
	);
	await waitForWatch(page, errors);
	await waitForState(page, errors, {
		deadline: Date.now() + timeoutMs,
		description: "rendered video",
		predicate: (state) => state.videoTimestamp !== undefined && state.painted && state.controlLabel === "Pause",
	});

	let playing: Sample;
	const interactionDeadline = Date.now() + timeoutMs;
	const tone = new ToneCheck({ codec, channels: tones.length });
	let failedAudio: Sample | undefined;
	try {
		playing = await waitForState(page, errors, {
			deadline: interactionDeadline,
			description: "the audio tone",
			predicate: (state) => {
				const result = tone.read(state);
				if (result === "failed") {
					failedAudio = state;
					throw new Failure("audio tone", `after 3 s of playback: ${JSON.stringify(state)}`);
				}
				return result === "heard";
			},
		});
	} catch (err) {
		// Only a tone wait that ran out is an audio check failure; a page error reports as itself.
		if (!(err instanceof Failure)) throw err;
		// `wrong tone` is the marker the harness's control requires: audible audio from the pinned
		// rendition, in the publisher's layout, that does not carry its tones. Anything else failing is
		// a plain audio failure.
		const state = failedAudio ?? (await readPlayerState(page));
		const wrongTone =
			state.audioCodec?.split(".")[0] === codec &&
			audioPlays(state) &&
			state.audioChannels === tones.length &&
			state.tones?.length === tones.length &&
			state.tones.every(({ rms }) => rms >= TONE_CHECK.minRms);
		console.error(
			`audio check failed: ${wrongTone ? "wrong tone: " : ""}the ${codec} rendition plays ${state.audioCodec} ` +
				`with ${state.audioChannels} channels, per channel ${JSON.stringify(state.tones)}, want ${tones} Hz, ` +
				`loudest ${state.toneHz?.toFixed(0)} Hz`,
		);
		console.error(err.message);
		return false;
	}

	await pause(page);
	await waitForState(page, errors, {
		deadline: interactionDeadline,
		description: "paused player UI",
		predicate: (state) =>
			state.paused && state.pausedAttribute && state.controlLabel === "Play" && state.centerPlayVisible,
	});
	const paused = await waitForStablePause(page, errors, interactionDeadline);
	if (!paused.painted) throw new Error(`pause cleared the preview frame: ${JSON.stringify(paused)}`);

	await page.locator(SELECTORS.ui).locator(SELECTORS.centerPlay).click();
	const resumed = await waitForState(page, errors, {
		deadline: interactionDeadline,
		description: "resumed playback",
		predicate: (state) =>
			!state.paused &&
			!state.pausedAttribute &&
			state.controlLabel === "Pause" &&
			!state.centerPlayVisible &&
			state.videoFrames > paused.videoFrames &&
			state.videoTimestamp !== undefined &&
			state.videoTimestamp > (paused.videoTimestamp ?? -1) &&
			state.audioBytes > paused.audioBytes,
	});

	throwPageErrors(errors);
	const heard = playing.tones?.map(({ share }, channel) => `${tones[channel]} Hz ${share.toFixed(2)}`).join(", ");
	console.error(
		`rendered, paused, and resumed ${broadcast}: video=${resumed.videoFrames} frames audio=${resumed.audioBytes} bytes of ${playing.audioCodec} (${heard})`,
	);
	await closeSessions(page);
	return true;
}

let code = 1;
try {
	if (!finishing && role === "subscribe") {
		// Every rendition is judged, even after one fails, so the wrong-tone control sees each refuse.
		let heard = true;
		for (const codec of codecs) heard = (await watch(codec)) && heard;
		code = heard ? 0 : 1;
	} else if (finishing) {
		const [page, errors] = await open(
			browser,
			pageUrl(server.origin, `finish-${role}`, {
				url,
				broadcast,
				frames: values.frames ?? "10",
				timeout: String(timeoutMs),
				...(values.version ? { versions: values.version } : {}),
			}),
			role,
			role === "subscribe",
		);
		const wait = (field: "ready" | "ended" | "result") =>
			waitForReport<FinishState>(page, errors, FINISH_EVENT, {
				deadline: Date.now() + timeoutMs,
				description: `finish ${field}`,
				predicate: (state) => {
					if (state.error) throw new Error(state.error);
					return !!state[field];
				},
			});
		const ready = await wait("ready");
		if (role === "subscribe") {
			console.error("finish reader ready");
			const input = createInterface({ input: process.stdin });
			try {
				if ((await input.question("")) !== "read") throw new Error("expected finish read release");
			} finally {
				input.close();
			}
			await page.evaluate(() => window.interopFinish?.read());
		} else {
			console.error(`finish ready linger_us=${ready.lingerUs}`);
			await wait("ended");
			console.error("finish ended");
			const input = createInterface({ input: createReadStream(values["finish-ack"] as string) });
			try {
				if ((await input[Symbol.asyncIterator]().next()).value !== "complete")
					throw new Error("expected finish acknowledgement");
			} finally {
				input.close();
			}
			await page.evaluate(() => window.interopFinish?.acknowledge());
		}
		console.error((await wait("result")).result);
		code = 0;
	} else {
		await open(
			browser,
			pageUrl(server.origin, role, {
				url,
				broadcast,
				...(media ? { media: MEDIA_PATH } : {}),
				...(values.version ? { versions: values.version } : {}),
			}),
			role,
		);
		console.error(`publishing ${broadcast} (${media}) to ${url}`);
		// Stream until the orchestrator stops us.
		await new Promise((resolve) => process.once("SIGTERM", resolve));
		code = 0;
	}
} finally {
	// `code` is 0 only when the role's checks all passed, so it decides whether the trace is kept.
	await finishTraces(code !== 0);
	// Close every session before the browser: closing it, or even the page, can end them without
	// a close, leaving the relay to time them out.
	for (const page of browser.contexts().flatMap((context) => context.pages())) {
		await page.evaluate(() => window.interopFinish?.close()).catch(() => {});
		await closeSessions(page);
		await page.close().catch(() => {});
	}
	await browser.close().catch(() => {});
	server.stop();
}
process.exit(code);
