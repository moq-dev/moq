/**
 * Browser media QA: does a viewer actually get advancing, synchronized media, and does the player
 * recover from the lifecycle changes an application makes?
 *
 * The interop matrix (`driver.ts`) answers "did bytes arrive and did a pixel light up". That passes
 * on a frozen picture, on silence, and on audio a second out of step. This drives the deterministic
 * fixture instead (`src/fixture.ts`), whose media says what it is, and measures both sinks: the
 * frame counter painted on the canvas and the tone step on the audio graph. Everything asserted
 * here is browser output. Nothing here says anything about what a physical speaker emits.
 *
 * Launches with Chromium's gesture-required autoplay policy. The capture case adds a fake device
 * while Playwright controls permission. No page reloads: the publisher reports when it is ready.
 * `--publisher-engine` and `--player-engine` pick each role's engine, so a Firefox publisher takes
 * the capture path Chromium never does.
 *
 *     bun media.ts --url http://127.0.0.1:4443 [--timeout 30] [--cases pause,detach]
 *     bun media.ts --url ... --publisher-engine firefox --player-engine chromium
 *     bun media.ts --url ... --fault silent-audio --cases none --expect-fail "audio tone"
 *     bun media.ts --url ... --lag --cases late-join --expect-fail "late join reaches live"
 *     bun media.ts --url ... --publisher native --broadcast B [--cases audio-switch]
 *     bun media.ts --url ... --moq target/debug/moq --echo-check target/debug/interop-echo --cases feedback --focused
 *
 * `--publisher native` watches a broadcast someone else publishes with the same pattern (interop.sh
 * runs ffmpeg into the Rust CLI, see `src/native.ts`) instead of opening the fixture, so only the
 * cases that need nothing from the publisher's page run.
 *
 * The `feedback` case reads the player's viewer feedback back through the Rust CLI's `export echo`
 * and checks it with `interop-echo`, so it needs `--moq` and `--echo-check`, the binaries to run.
 * It runs by default, so the plain runs above need both too.
 *
 * The AAC cases need a publisher that can encode AAC, which Chromium does only through a platform
 * encoder. Where it has none, selecting them exits {@link SKIPPED} after the capability probe.
 *
 * @module
 */
import { parseArgs } from "node:util";
import type MoqWatch from "@moq/watch/element";
import type { Browser, Page } from "playwright";
import {
	type BrowserErrors,
	check,
	command,
	ENGINES,
	type Engine,
	Failure,
	finishTraces,
	launch,
	open,
	POLL_INTERVAL_MS,
	pageUrl,
	pause,
	readCaptureState,
	readFixtureState,
	readPlayerState,
	relabel,
	SELECTORS,
	serve,
	sleep,
	startTrace,
	throwPageErrors,
	waitFor,
	waitForFixture,
	waitForResources,
	waitForState,
	waitForWatch,
} from "./harness";
import { type Capabilities, capturePath, missing, probe, type Role } from "./src/capabilities";
import {
	ALT_AUDIO,
	AUDIBLE_RMS,
	AUDIO_HOLDS,
	type AudioHold,
	audioPlays,
	CHANGED_SAMPLE_RATE,
	FAULTS,
	KEYFRAME_INTERVAL_MS,
	LONG_FRAMES,
	type LongFrame,
	leakedPlayerStarted,
	MAIN_PAUSES,
	type MainPause,
	type Resources,
	reachesLive,
	SAMPLE_MS,
	SAMPLE_RATE,
	type Sample,
} from "./src/contract";
import { type GapReport, gaps, type Silence } from "./src/gaps";
import * as Pattern from "./src/pattern";
import { resumeSkew } from "./src/resume";

/** Cases beyond the mandatory capability probe, publisher readiness, and cold start. */
const CASES = [
	"capture-denial",
	"pause",
	"disable",
	"rejoin",
	"detach",
	"republish",
	"replacement",
	"late-join",
	"rename",
	"audio-format",
	"audio-switch",
	"mute-volume",
	"feedback",
] as const;

/** Cases that need the publisher to encode AAC, run only when selected. */
const AAC_CASES = ["aac", "audio-codec"] as const;

/** Cases a native publisher supports: those that drive only the player. */
const NATIVE_CASES = ["audio-switch"] as const;

type Case = (typeof CASES)[number] | (typeof AAC_CASES)[number];
const KNOWN: readonly Case[] = [...CASES, ...AAC_CASES];

/** The exit code of a run whose selected cases this host cannot run, which interop.sh records as a skip. */
const SKIPPED = 77;

const { values } = parseArgs({
	options: {
		url: { type: "string" },
		"publisher-engine": { type: "string", default: "chromium" },
		"player-engine": { type: "string", default: "chromium" },
		publisher: { type: "string", default: "fixture" },
		broadcast: { type: "string" },
		timeout: { type: "string", default: "30" },
		fault: { type: "string", default: "none" },
		cases: { type: "string" },
		focused: { type: "boolean", default: false },
		leak: { type: "boolean", default: false },
		lag: { type: "boolean", default: false },
		"expect-fail": { type: "string" },
		moq: { type: "string" },
		"echo-check": { type: "string" },
	},
});

const url = values.url;
const timeoutMs = Number.parseFloat(values.timeout ?? "30") * 1000;
const fault = values.fault ?? "none";
const expectFail = values["expect-fail"];
const native = values.publisher === "native";
const isEngine = (name: string): name is Engine => ENGINES.some((engine) => engine === name);
const requestedPublisher = values["publisher-engine"] ?? "chromium";
const requestedPlayer = values["player-engine"] ?? "chromium";
const replacementVersions = ["moq-lite-07", "moq-lite-06", "moq-transport-22"];
const selected = new Set<string>(
	values.cases === undefined
		? native
			? NATIVE_CASES
			: CASES
		: values.cases === "none"
			? []
			: values.cases.split(","),
);
const unknown = [...selected].filter((name) => !(native ? NATIVE_CASES : KNOWN).some((c: string) => c === name));
if (
	!url ||
	!Number.isFinite(timeoutMs) ||
	timeoutMs <= 0 ||
	!FAULTS.some((f) => f === fault) ||
	unknown.length > 0 ||
	!isEngine(requestedPublisher) ||
	!isEngine(requestedPlayer) ||
	(values.focused && (values.cases === undefined || selected.size === 0)) ||
	(values.publisher !== "fixture" && !native) ||
	native !== (values.broadcast !== undefined) ||
	(native && (fault !== "none" || values.leak || values.lag || requestedPublisher !== "chromium")) ||
	(selected.has("feedback") && (values.moq === undefined || values["echo-check"] === undefined))
) {
	console.error(
		`usage: media.ts --url U [--publisher-engine ${ENGINES.join("|")}] [--player-engine ${ENGINES.join("|")}] [--timeout S>0] [--fault ${FAULTS.join("|")}] [--cases none|${KNOWN.join(",")}] [--focused] [--leak] [--lag] [--expect-fail TEXT] [--moq PATH --echo-check PATH (required by feedback)]\n` +
			`       media.ts --url U --publisher native --broadcast B [--player-engine ${ENGINES.join("|")}] [--cases none|${NATIVE_CASES.join(",")}] [--expect-fail TEXT]`,
	);
	process.exit(2);
}
const publisherEngine = requestedPublisher as Engine;
const playerEngine = requestedPlayer as Engine;
if (publisherEngine !== "chromium" && selected.delete("capture-denial")) {
	console.error(
		`SKIP capture-denial: Playwright cannot change camera and microphone grants mid-context in ${publisherEngine}`,
	);
	if (selected.size === 0) process.exit(SKIPPED);
}
const wants = (name: Case) => selected.has(name);

// process.exit narrows `url` above, but not inside the function declarations below.
const relay: string = url;

/**
 * The relay URL a page in `engine` dials. Chromium keeps normal transport selection; the others
 * explicitly use WebSocket, so a run never measures their QUIC paths.
 */
function relayFor(engine: Engine): string {
	const address = new URL(relay);
	if (engine !== "chromium") address.protocol = address.protocol === "https:" ? "wss:" : "ws:";
	return address.toString();
}

/** What `@moq/publish` logs when it captures through a `<video>` element; see its `processor.ts`. */
const CAPTURE_FALLBACK_WARNING = "MediaStreamTrackProcessor polyfill";

/** How long each media measurement window runs. Long enough to cover several tone cycles. */
const WINDOW_MS = 4000;

/** How long a state change (pause, unsubscribe, republish) has to take effect. */
const SETTLE_MS = 6000;

/** The replacement case's fixed player delay, so the switch bound below can count it. */
const REPLACEMENT_DELAY_MS = 50;

/**
 * How long a following player may take to present a replacement or fallback once the new route is
 * ready or the old one withdrawn. Routing: the relay holds a route change that arrived over a hop
 * chain (lite-06 and older, or moq-transport) for its update hold (moq-net's
 * `origin::DEFAULT_UPDATE_HOLD`; lite-07 and the JS origin hold none), and the announcement plus
 * the catalog and track subscriptions take five loopback round trips, each charged at QUIC's 1 ms
 * timer granularity. Presentation: a keyframe interval of codec cadence, one frame to decode, and
 * the player's delay. Observation: one page sample and one driver poll.
 */
const SWITCH_MS = Math.ceil(
	300 + 5 + KEYFRAME_INTERVAL_MS + 1000 / Pattern.FPS + REPLACEMENT_DELAY_MS + SAMPLE_MS + POLL_INTERVAL_MS,
);

/** Fraction of a window's samples that must be readable, carry a tone, and be in sync. */
const AGREEMENT = 0.9;

/**
 * Presented frames per second a window must sustain, as a fraction of the fixture's rate.
 *
 * Well under 1: the probe samples asynchronously, the encoder drops frames under load, and a
 * headless run shares a CPU with the publisher. The bar is "the picture is advancing at roughly
 * the source rate", not "every frame arrived".
 */
const MIN_RATE = 0.5;

/**
 * Tolerated audio/video skew, in tone steps, so 200ms per step either way.
 *
 * The analyser's window straddles a step boundary for about a fifth of every step, and the canvas
 * holds the frame painted up to one frame ago, so a perfectly synchronized stream still reads one
 * step off some of the time. Two steps is not boundary noise.
 */
const MAX_SKEW_STEPS = 1;

/** Whether a sample plays the picture's own tone: audible, and within the tolerated skew of the frame it shows. */
const playsInSync = (s: Sample) =>
	s.frameId !== undefined &&
	s.toneStep !== undefined &&
	Math.abs(Pattern.stepSkew(s.toneStep, Pattern.expectedStep(s.frameId))) <= MAX_SKEW_STEPS;

const percentile = (values: number[], p: number) => {
	if (values.length === 0) return Number.NaN;
	const sorted = [...values].sort((a, b) => a - b);
	return sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * p))];
};

/** Collect distinct samples from the player for `ms`, so a window can be measured after the fact. */
async function collect(page: Page, errors: BrowserErrors, ms: number): Promise<Sample[]> {
	const samples: Sample[] = [];
	const deadline = Date.now() + ms;
	while (Date.now() < deadline) {
		throwPageErrors(errors);
		const sample = await readPlayerState(page).catch(() => undefined);
		if (sample && sample.seq !== samples[samples.length - 1]?.seq) samples.push(sample);
		await sleep(SAMPLE_MS / 2);
	}
	throwPageErrors(errors);
	return samples;
}

/** How long the presented frame must hold still to count as stopped. */
const FROZEN_MS = 1000;

/** How long the picture is watched after a pause settles, to prove it stays on the one frame. */
const HELD_MS = 1500;

/**
 * Wait until the presented frame stops moving, and return the frame it stopped on.
 *
 * The picture, not a status flag, is what a viewer sees stop, so this is what "playback stopped"
 * has to mean. A canvas that goes unreadable counts as stopped too.
 */
async function waitFrozen(page: Page, errors: BrowserErrors, assertion: string, description: string): Promise<number> {
	const deadline = Date.now() + SETTLE_MS;
	let frame: number | undefined;
	let since = Date.now();
	while (Date.now() < deadline) {
		throwPageErrors(errors);
		const current = (await readPlayerState(page).catch(() => undefined))?.frameId;
		if (current !== frame) {
			frame = current;
			since = Date.now();
		} else if (Date.now() - since >= FROZEN_MS) {
			return frame ?? 0;
		}
		await sleep(POLL_INTERVAL_MS);
	}
	throwPageErrors(errors);
	throw new Failure(assertion, `${description}: the presented frame is still advancing, now ${frame}`);
}

/**
 * A presented frame at most this far behind the fixture's painted counter counts as live.
 *
 * The lag spans capture, encode, relay, playout delay, and decode. Loaded runs settle at 4 to 24
 * frames with spikes to 33, while a player stuck on the GOP from before a demand gap sits 60 or more
 * behind.
 */
const LIVE_LAG_FRAMES = 45;

/** How long a latecomer may take to present its first frame, from its page loading. Loaded runs take up to 2.6s. */
const LATE_START_MS = 5000;

/** How long a latecomer may take to reach live after its first frame. Loaded runs take up to 0.3s. */
const LATE_CATCHUP_MS = 2000;

/** A player delay far enough behind {@link LIVE_LAG_FRAMES} that `--lag` must fail "late join reaches live". */
const LAGGED_DELAY = "3s";

const framesToMs = (frames: number) => Math.round((frames * 1000) / Pattern.FPS);

/**
 * Wait until the player is playing within {@link LIVE_LAG_FRAMES} of the frame the fixture last
 * painted, and report how far behind its first reading was.
 *
 * Both pages are read at once, in separate browsers, so the lag is what a viewer would see against
 * the source. After a demand gap the relay may hand over the GOP from before the gap, so the first
 * frame can be stale; `assertion` names the check that playback then fast-forwards to live.
 *
 * Only a frame that moved since the last reading counts. The player paints the first frame it decodes
 * as a preview and holds it until its sync delay comes up, so a held frame says nothing about where
 * playback runs: a player delayed seconds behind live still shows a near-live preview first.
 * Audio must also have left preroll, just as in measurePlayback: a new preview can replace an old
 * one while the audio buffer is still filling, so a changed canvas alone does not prove playback.
 *
 * A `resumed` player gets the full timeout to start moving again, and the catch-up window opens at
 * its first advancing frame. Every audible advancing pair before live is graded for A/V sync.
 */
async function waitForLive(
	publisher: Page,
	publisherErrors: BrowserErrors,
	player: Page,
	playerErrors: BrowserErrors,
	assertion: string,
	resumed = false,
): Promise<{ first: number; lag: number; after: number }> {
	const entered = Date.now();
	let since = entered;
	let started = !resumed;
	const startup = since + timeoutMs;
	// Watched from the catch-up window's start, so a failure can tell a starved host from a stuck page.
	// `top` exits on its own after a window, so a throw from a check below leaves nothing running long.
	let host = started ? watchHost(assertion, WINDOW_MS) : undefined;
	// When the player's latest sample arrived: a page whose main thread stopped stops sampling, and its
	// last sample then reads as a player stuck behind live.
	let sampled: { seq: number; at: number } | undefined;
	let first: number | undefined;
	let lag: number | undefined;
	let frame: number | undefined;
	// Samples carry the page's clock, so their trace lines count from the first one read.
	let origin: number | undefined;
	let moved = false;
	// Live needs audio playing too, so a failure says whether audio or the picture held it back.
	let audio = "unread";
	while (Date.now() < (started ? since + LATE_CATCHUP_MS : startup)) {
		throwPageErrors(publisherErrors);
		throwPageErrors(playerErrors);
		const [fixture, state] = await Promise.all([readFixtureState(publisher), readPlayerState(player)]).catch(
			() => [],
		);
		if (state && state.seq !== sampled?.seq) sampled = { seq: state.seq, at: Date.now() };
		if (fixture && state?.frameId !== undefined) {
			origin ??= state.at;
			const start = origin;
			if (resumed) {
				const skew = resumeSkew(state, frame);
				if (skew !== undefined)
					check(
						Math.abs(skew) <= MAX_SKEW_STEPS * Pattern.STEP_MS,
						"resume audio/video sync",
						() => `${assertion}: offset ${skew}ms; ${traceLine(state, start)}`,
					);
			}
			lag = fixture.frameId - state.frameId;
			first ??= lag;
			audio = audioPlays(state)
				? "playing"
				: `${state.audioContext ?? "not built"}${state.audioStalled ? " and buffering" : ""}${state.audioTimestamp ? "" : " with nothing anchored"}`;
			moved = frame !== undefined && state.frameId !== frame;
			if (moved && !started) {
				started = true;
				since = Date.now();
				host = watchHost(assertion, WINDOW_MS);
			}
			const live = reachesLive({
				previous: frame,
				source: fixture.frameId,
				sample: state,
				bound: LIVE_LAG_FRAMES,
			});
			frame = state.frameId;
			if (live) {
				host?.process.kill();
				return { first, lag, after: Date.now() - since };
			}
		}
		await sleep(POLL_INTERVAL_MS);
	}
	throwPageErrors(publisherErrors);
	throwPageErrors(playerErrors);
	const failure = new Failure(
		assertion,
		`${moved ? "still" : "held a frame"} ${lag === undefined ? "?" : framesToMs(lag)}ms behind the fixture ` +
			`${started ? LATE_CATCHUP_MS : timeoutMs}ms after the first frame, against a ${framesToMs(LIVE_LAG_FRAMES)}ms bound for playback; audio ${audio}; ` +
			`the player's latest sample arrived ${sampled ? Date.now() - sampled.at : "?"}ms ago`,
	);
	await explainStalls(player, { start: entered, end: Date.now() }, assertion, host);
	throw failure;
}

/**
 * Measure one window of playback, opened once the player has filled its audio buffer and plays.
 *
 * A player shows its first frame as soon as it decodes, then holds that frame silent while it buffers
 * up to its sync delay, which rises past 400ms under load. A window opened on that held frame counts
 * the buffering as missing tone. A resume onto the fixture's on-demand audio first reads the epoch
 * its encoder ended while unwatched, a declared silence rather than a stall, until the retained audio
 * it encodes again arrives. Only the ring playing anchored audio opens the window, never a tone, so
 * silence still fails {@link assertMedia} rather than this wait.
 */
async function measurePlayback(player: Page, playerErrors: BrowserErrors, label: string): Promise<void> {
	await waitForState(player, playerErrors, {
		deadline: Date.now() + SETTLE_MS,
		assertion: "playback starts",
		description: `${label}: the audio buffer to fill to the player's delay and play`,
		predicate: audioPlays,
	});
	await (await observe(player, playerErrors, label)).grade();
}

/** Detach the player and wait until it releases every session, audio graph, and worker it `held`. */
async function detach(player: Page, playerErrors: BrowserErrors, held: Resources): Promise<void> {
	await command(player, "detach");
	await waitForResources(player, playerErrors, {
		deadline: Date.now() + SETTLE_MS,
		assertion: "resource baseline",
		description: `every session, audio graph, and worker to be released (held ${JSON.stringify(held)} while playing)`,
		predicate: (r) => r.transports === 0 && r.sockets === 0 && r.audioContexts === 0 && r.workers === 0,
	});
}

/** How {@link observe} collects and grades a window. */
type Observe = {
	/** How long to collect, in milliseconds. */
	ms?: number;
	/** Whether `grade` also holds the window to {@link assertMedia}, after the caller's own checks. */
	media?: boolean;
};

/**
 * Collect one window while the host is watched, so a window that fails `grade`, whether on a
 * caller's own checks or on {@link assertMedia}, prints every reading in it and what stalled the
 * pages, and the summary can be traced back to the readings behind it. With `explain`, a window that
 * passes prints what stalled the pages too.
 */
async function observe(
	player: Page,
	playerErrors: BrowserErrors,
	label: string,
	{ ms = WINDOW_MS, media = true }: Observe = {},
): Promise<{ samples: Sample[]; grade: (checks?: () => void, explain?: boolean) => Promise<void> }> {
	const start = Date.now();
	const host = watchHost(label, ms);
	const samples = await collect(player, playerErrors, ms);
	// A source hold plays out at the player up to its delay later, so the window's audio covers that far back.
	const lead = Math.max(0, ...samples.map((sample) => sample.delay));
	const bounds = { start, end: Date.now(), lead };
	const grade = async (checks?: () => void, explain = false) => {
		try {
			checks?.();
			if (media) assertMedia(samples, label);
			if (explain) await explainStalls(player, bounds, label, host);
		} catch (err) {
			// Timed from the window's start, as explainStalls times its evidence, so the lists line up.
			console.error(`  ${label}: ${samples.length} samples`);
			for (const sample of samples) console.error(traceLine(sample, start));
			await explainStalls(player, bounds, label, host);
			throw err;
		} finally {
			host?.process.kill();
		}
	};
	return { samples, grade };
}

/**
 * How long a failed window waits for each page to report its long animation frames. Playwright puts
 * no timeout on an evaluate, so a page whose main thread never returns would otherwise hold the
 * failure, the other page's evidence, the host's and the browser cleanup until the job times out.
 */
const STALL_READ_MS = 2000;

/** How often the host's busiest processes are read during a window. */
const HOST_INTERVAL_S = 0.5;

/**
 * Read the host's busiest processes for the `ms` of one window, on Linux, where `top` has a batch
 * mode. A page's main thread stopping for hundreds of milliseconds is either the page's own work or a
 * starved host, and only the host can say which.
 */
function watchHost(
	label: string,
	ms: number,
): { process: Bun.Subprocess<"ignore", "pipe", "ignore">; output: Promise<string>; started: number } | undefined {
	if (process.platform !== "linux") return undefined;
	const iterations = Math.ceil(ms / 1000 / HOST_INTERVAL_S) + 1;
	// Evidence only: a host without `top` loses this part of a failure's explanation, not the window.
	try {
		const started = Date.now();
		const top = Bun.spawn(
			["top", "-b", "-c", "-w", "512", "-d", String(HOST_INTERVAL_S), "-n", String(iterations)],
			{ stdin: "ignore", stdout: "pipe", stderr: "ignore" },
		);
		return { process: top, output: new Response(top.stdout).text(), started };
	} catch (err) {
		console.error(`  ${label}: host processes unavailable: ${err}`);
		return undefined;
	}
}

// A process as `top -c` prints it, cut to what tells the processes apart: the binary, plus the type of
// a Chromium child (renderer, gpu-process, utility), whose binaries all share one name.
function processName(command: string): string {
	const [binary = "", ...args] = command.split(/\s+/);
	const type = args.find((arg) => arg.startsWith("--type="))?.slice("--type=".length);
	const name = binary.split("/").pop() ?? binary;
	return type ? `${name}:${type}` : name;
}

/**
 * Read the entries of a page's epoch-stamped log (`key`) that overlap `bounds`, giving up after
 * STALL_READ_MS: Playwright puts no timeout on an evaluate, and a page still blocked never answers.
 */
async function readLog<T extends { at: number; duration: number }>(
	page: Page,
	key: string,
	bounds: { start: number; end: number },
): Promise<T[] | "unavailable"> {
	let timer: ReturnType<typeof setTimeout> | undefined;
	try {
		const unanswered = new Promise<never>((_, reject) => {
			timer = setTimeout(
				() => reject(new Error(`no answer within ${STALL_READ_MS}ms, so its main thread is still blocked`)),
				STALL_READ_MS,
			);
		});
		return await Promise.race([
			page.evaluate(
				({ key, from, to }) => {
					// A page that keeps no such log measured nothing, which must not read as no stalls.
					const log = (globalThis as unknown as Record<string, T[] | "unavailable" | undefined>)[key];
					if (!Array.isArray(log)) return "unavailable" as const;
					return log.filter((entry) => entry.at + entry.duration >= from && entry.at <= to);
				},
				{ key, from: bounds.start, to: bounds.end },
			),
			unanswered,
		]);
	} finally {
		clearTimeout(timer);
	}
}

/**
 * Print what stopped the pages during a window that failed or asked to be explained: each page's long animation frames with the
 * scripts that ran in them where the browser reports those, its main thread's pauses, where its audio
 * stood still, and the host's busiest processes.
 *
 * Evidence only. A page that cannot be read leaves its part out rather than masking the failure.
 */
async function explainStalls(
	player: Page,
	bounds: { start: number; end: number; lead?: number },
	label: string,
	host: ReturnType<typeof watchHost>,
): Promise<void> {
	// The window is already collected, so a plain evaluate's user activation can no longer skew it, and
	// unlike `inspect` it reads a non-Chromium player too. The bounds come from the driver's clock,
	// which the pages' epoch timestamps share, so each log reports on its own and one that cannot be
	// read leaves the others' evidence intact.
	const { start } = bounds;
	const at = (ms: number) => `+${((ms - start) / 1000).toFixed(2)}s`;
	const report = async <T extends { at: number; duration: number }>(
		page: Page,
		what: string,
		key: string,
		range: { start: number; end: number },
		line: (entry: T) => string,
	) => {
		try {
			const entries = await readLog<T>(page, key, range);
			const count = entries === "unavailable" ? "unavailable in this browser" : entries.length;
			console.error(`  ${label}: ${what}: ${count}`);
			if (entries === "unavailable") return;
			for (const entry of entries) console.error(`    ${at(entry.at)} ${line(entry)}`);
		} catch (err) {
			console.error(`  ${label}: ${what} unread: ${err}`);
		}
	};
	// Where audio stood still. A hold covering the player's gap places it; none leaves it open. The
	// source's are looked up from as far back as the player's delay, since a hold plays out that late.
	const lead = { start: start - (bounds.lead ?? 0), end: bounds.end };
	for (const [name, page, range] of [
		["player", player, bounds],
		["source", sourcePage, lead],
	] as const) {
		if (!page) continue;
		await report<LongFrame>(
			page,
			`${name} long animation frames`,
			LONG_FRAMES,
			bounds,
			(frame) => `${frame.duration}ms (blocking ${frame.blocking}ms) ${frame.scripts}`,
		);
		await report<MainPause>(
			page,
			`${name} main thread pauses`,
			MAIN_PAUSES,
			bounds,
			(pause) => `${pause.duration}ms`,
		);
		await report<AudioHold>(
			page,
			`${name} audio holds`,
			AUDIO_HOLDS,
			range,
			(hold) => `${hold.stage} still for ${hold.duration}ms${hold.open ? " (still held)" : ""}`,
		);
	}

	if (!host) return;
	host.process.kill();
	const snapshots = (await host.output).split(/^top - /m).slice(1);
	// `top` may start after the window does, as a resumed wait's does once playback moves, so its
	// snapshots count from the same start as the frames above.
	const offset = (host.started - start) / 1000;
	console.error(`  ${label}: busiest host processes every ${HOST_INTERVAL_S}s`);
	for (const [index, snapshot] of snapshots.entries()) {
		const lines = snapshot.split("\n");
		const idle = lines.find((line) => line.startsWith("%Cpu"))?.match(/([\d.]+) id/)?.[1];
		const header = lines.findIndex((line) => /^\s*PID\s/.test(line));
		const busiest = lines
			.slice(header + 1, header + 7)
			.map((line) => line.trim().split(/\s+/))
			.filter((fields) => fields.length >= 12)
			.map((fields) => `${processName(fields.slice(11).join(" "))} ${fields[8]}%`);
		console.error(
			`    +${(offset + index * HOST_INTERVAL_S).toFixed(2)}s idle ${idle ?? "?"}%: ${busiest.join(", ")}`,
		);
	}
}

// One sample as a line: elapsed time, the frame on the canvas, the tone step heard against the one
// that frame belongs to, how far the tone stood above the noise floor, and whether audio was
// arriving at all, which separates a silent player from a publisher that stopped sending.
function traceLine(sample: Sample, start: number): string {
	const step = sample.frameId === undefined ? "?" : Pattern.expectedStep(sample.frameId);
	const margin = sample.toneDb !== undefined && sample.noiseDb !== undefined ? sample.toneDb - sample.noiseDb : 0;
	return (
		`    +${((sample.at - start) / 1000).toFixed(2)}s frame=${sample.frameId ?? "-"} ` +
		`step=${sample.toneStep ?? "-"}/${step} tone=${margin.toFixed(0)}dB ${sample.toneHz?.toFixed(0) ?? "-"}Hz ` +
		`rms=${sample.rms?.toFixed(3) ?? "-"} ats=${sample.audioTimestamp?.toFixed(0) ?? "-"} vts=${sample.videoTimestamp?.toFixed(0) ?? "-"} ` +
		`generation=${sample.generation ?? "-"} track=${sample.videoTrack ?? "-"} codec=${sample.videoCodec ?? "-"} ` +
		`paused=${sample.paused} delay=${sample.delay}ms skew=${sample.quality.avSkewMs ?? "-"}ms audio=${sample.audioBytes}B${sample.audioStalled ? " stalled" : ""} ` +
		`${sample.audioTrack ?? "-"}:${sample.audioCodec ?? "-"}/${sample.audioSampleRate ?? "-"}x${sample.audioChannels ?? "-"} speaker=${sample.speakerRms?.toFixed(3) ?? "-"}`
	);
}

/**
 * Assert the window shows advancing, audible, synchronized media, and report what it measured.
 *
 * Every number here is read at a sink: the frame counter off the canvas the renderer paints, and
 * the tone off the graph root that feeds the speakers.
 */
function assertMedia(samples: Sample[], label: string): void {
	check(samples.length >= 10, "sampling", () => `${label}: only ${samples.length} samples in the window`);
	check(
		samples.every(
			(sample) => sample.delay === sample.quality.delayMs && Math.floor(sample.syncDelay) === sample.delay,
		),
		"quality delay",
		() => `${label}: canonical delay diverged from Sync (${samples.at(-1)?.quality.delayMs}ms)`,
	);
	check(
		samples.every(
			(sample) =>
				sample.videoFrames === (sample.quality.video?.frames ?? 0) &&
				sample.decoderVideoFrames >= 0 &&
				sample.paintedFrames >= 0 &&
				sample.audioBytes >= 0,
		),
		"quality counters",
		() => `${label}: independent quality, decoder, or canvas counters were invalid`,
	);
	const startVideo = samples[0]?.quality.video;
	const endVideo = samples.at(-1)?.quality.video;
	check(
		(startVideo?.stalls ?? 0) === (endVideo?.stalls ?? 0) &&
			(startVideo?.stalledMs ?? 0) === (endVideo?.stalledMs ?? 0),
		"quality stall",
		() => `${label}: playback changed quality stall counters ${JSON.stringify(endVideo)}`,
	);
	const firstQuality = samples[0].quality;
	const lastQuality = samples.at(-1)?.quality;
	check((lastQuality?.startupMs ?? 0) > 0, "quality startup", () => `${label}: quality never recorded startup`);
	check(
		(lastQuality?.video?.frames ?? 0) - (firstQuality.video?.frames ?? 0) >=
			paintedFrameAdvance(samples) * MIN_RATE,
		"quality decoded frames",
		() => `${label}: decoded frame counter did not cover presented frames`,
	);
	check(
		(samples.at(-1)?.decoderVideoFrames ?? 0) - (samples[0]?.decoderVideoFrames ?? 0) >=
			paintedFrameAdvance(samples) * MIN_RATE,
		"decoder frames",
		() => `${label}: independent decoder counter did not cover presented frames`,
	);
	check(
		(samples.at(-1)?.audioBytes ?? 0) > (samples[0]?.audioBytes ?? 0),
		"quality audio bytes",
		() => `${label}: audio byte counter did not advance`,
	);
	const qualityAudioBytes = new Map<string, number>();
	let qualityAudioProgress = false;
	for (const sample of samples) {
		const audio = sample.quality.audio;
		if (!audio) continue;
		const rendition = audio.rendition ?? "";
		const previous = qualityAudioBytes.get(rendition);
		if (previous !== undefined && audio.bytes > previous) qualityAudioProgress = true;
		qualityAudioBytes.set(rendition, audio.bytes);
	}
	check(qualityAudioProgress, "quality audio bytes", () => `${label}: canonical quality audio bytes did not advance`);
	const healthWindows = new Map<string, Sample["quality"]>();
	for (const sample of samples) {
		if (sample.quality.verdict === "unknown") continue;
		const video = sample.quality.video;
		const audio = sample.quality.audio;
		const key = JSON.stringify({
			verdict: sample.quality.verdict,
			video: video && [video.frames, video.bytes, video.late, video.errors, video.stalls, video.stalledMs],
			audio: audio && [audio.frames, audio.bytes, audio.late, audio.errors, audio.stalls, audio.stalledMs],
			transport: sample.quality.transport,
		});
		healthWindows.set(key, sample.quality);
	}
	const graded = [...healthWindows.values()];
	const healthy = graded.filter((quality) => quality.verdict === "healthy");
	check(graded.length >= 2, "quality health", () => `${label}: fewer than two graded quality windows were observed`);
	check(
		healthy.length >= 2,
		"quality health",
		() => `${label}: fewer than two healthy quality windows were observed`,
	);
	const readable = samples.filter((s) => s.frameId !== undefined);
	check(
		readable.length >= samples.length * AGREEMENT,
		"pattern readable",
		() => `${label}: ${readable.length}/${samples.length} presented frames carried a readable fixture pattern`,
	);

	const first = readable[0];
	const last = readable[readable.length - 1];
	const elapsed = (last.at - first.at) / 1000;
	const advance = (last.frameId ?? 0) - (first.frameId ?? 0);
	const rate = advance / elapsed;
	const want = Pattern.FPS * MIN_RATE;
	check(
		rate >= want,
		"video progress",
		() =>
			`${label}: presented ${advance} frames in ${elapsed.toFixed(1)}s, ${rate.toFixed(1)}fps against a ${want.toFixed(1)}fps floor`,
	);

	const back = readable.findIndex((s, i) => i > 0 && (s.frameId ?? 0) < (readable[i - 1].frameId ?? 0));
	check(
		back < 0,
		"video monotonic",
		() =>
			`${label}: presented frame went backwards, ${readable[back - 1]?.frameId} then ${readable[back]?.frameId}`,
	);

	const toned = samples.filter((s) => s.toneStep !== undefined);
	check(
		toned.length >= samples.length * AGREEMENT,
		"audio tone",
		() => `${label}: ${toned.length}/${samples.length} samples carried the fixture tone above the noise floor`,
	);

	const skews = samples
		.filter((s) => s.frameId !== undefined && s.toneStep !== undefined)
		.map((s) => Pattern.stepSkew(s.toneStep as number, Pattern.expectedStep(s.frameId as number)));
	check(skews.length > 0, "audio/video sync", () => `${label}: no sample carried both a frame and a tone`);

	const aligned = skews.filter((skew) => Math.abs(skew) <= MAX_SKEW_STEPS);
	const median = percentile(skews.map(Math.abs), 0.5) * Pattern.STEP_MS;
	const p95 = percentile(
		skews.map((s) => Math.abs(s) * Pattern.STEP_MS),
		0.95,
	);
	check(
		aligned.length >= skews.length * AGREEMENT && median <= MAX_SKEW_STEPS * Pattern.STEP_MS,
		"audio/video sync",
		() =>
			`${label}: ${aligned.length}/${skews.length} samples within ${MAX_SKEW_STEPS * Pattern.STEP_MS}ms, median skew ${median.toFixed(0)}ms`,
	);
	const qualitySkews = samples
		.filter(
			(sample) =>
				sample.quality.avSkewMs !== undefined && sample.frameId !== undefined && sample.toneStep !== undefined,
		)
		.map((sample) => ({
			quality: sample.quality.avSkewMs as number,
			output:
				Pattern.stepSkew(sample.toneStep as number, Pattern.expectedStep(sample.frameId as number)) *
				Pattern.STEP_MS,
		}));
	check(qualitySkews.length >= 2, "quality A/V skew", () => `${label}: too few quality A/V skew samples`);
	const qualityAligned = qualitySkews.filter(
		({ quality, output }) => Math.abs(quality + output) <= MAX_SKEW_STEPS * Pattern.STEP_MS,
	);
	check(
		qualityAligned.length >= qualitySkews.length * AGREEMENT,
		"quality A/V skew",
		() => `${label}: ${qualityAligned.length}/${qualitySkews.length} canonical A/V skew samples agreed with output`,
	);

	const margin = percentile(
		toned.map((s) => (s.toneDb ?? 0) - (s.noiseDb ?? 0)),
		0.5,
	);
	console.error(
		`  ${label}: ${rate.toFixed(1)}fps presented over ${advance} frames, tone ${margin.toFixed(0)}dB above the floor, ` +
			`skew median ${median.toFixed(0)}ms p95 ${p95.toFixed(0)}ms (browser output, not a speaker)`,
	);
}

function paintedFrameAdvance(samples: Sample[]): number {
	return samples.length < 2 ? 0 : (samples.at(-1)?.paintedFrames ?? 0) - (samples[0]?.paintedFrames ?? 0);
}

/** A silence longer than an Opus frame prints what stalled the pages. It fails nothing. */
const EXPLAIN_GAP_MS = 20;

/**
 * Change the audio a player is receiving and grade one window across the change: the player has to
 * follow onto `arrived` and stay there, with the window's tone and sync held to the same agreement
 * as any other. A tap on the same graph counts every silent quantum in the window. The longest silence
 * in the handoff and in the playback after it are printed, not graded, with what stalled the pages when
 * either is longer than EXPLAIN_GAP_MS.
 *
 * A silence the ring ran dry for means no audio reached it for longer than it holds: the delay less the
 * output latency. That is usually the player's main thread, which receives and decodes, stopped on a
 * host short of CPU, and it can come seconds after a gapless change, the likelier as the "auto" delay
 * falls from its cold-start prior. A stalled source or late delivery does it too, so check it against
 * both pages' main thread pauses and audio holds, the audio thread's pauses and the host load printed
 * with it. Any other silence was played: a hole in the audio or a wait for the clock.
 */
async function followAudio(
	player: Page,
	playerErrors: BrowserErrors,
	label: string,
	change: () => Promise<void>,
	arrived: (sample: Sample, before: Sample) => boolean,
): Promise<void> {
	console.error(`=== ${label} ===`);
	const before = await readPlayerState(player);
	const tap = await player.locator(SELECTORS.watch).evaluateHandle(async (el: MoqWatch, floor) => {
		const root = el.audio.out.root.peek();
		if (!root) throw new Error("missing player audio output");
		await root.context.audioWorklet.addModule("/gap-worklet.js");
		const node = new AudioWorkletNode(root.context, "gap", { numberOfOutputs: 0, processorOptions: { floor } });
		const disconnect = () => {
			root.disconnect(node);
			node.port.close();
		};
		// Wait for the audio thread to start measuring before triggering the change.
		const ready = Promise.withResolvers<void>();
		const report = Promise.withResolvers<GapReport | undefined>();
		node.onprocessorerror = () => {
			ready.resolve();
			report.resolve(undefined);
		};
		node.port.onmessage = ({ data }) => {
			if (data === "ready") ready.resolve();
			else report.resolve(data);
		};
		root.connect(node);
		await ready.promise;
		return {
			disconnect,
			async finish() {
				if (el.audio.out.root.peek() !== root || root.context.state !== "running") return;
				node.port.postMessage("finish");
				return report.promise;
			},
		};
	}, AUDIBLE_RMS);
	let window: Awaited<ReturnType<typeof observe>>;
	let report: GapReport | undefined;
	try {
		await change();
		window = await observe(player, playerErrors, label);
		report = await tap.evaluate((tap) => tap.finish());
	} finally {
		await tap.evaluate((tap) => tap.disconnect());
		await tap.dispose();
	}
	const samples = window.samples;
	const first = samples.findIndex((sample) => arrived(sample, before));
	const now = samples[samples.length - 1];
	// The new track is heard once the player has played its delay past selecting it.
	const { handoff, steady } = gaps(
		report?.silences ?? [],
		samples[first] ? samples[first].at + samples[first].delay : 0,
	);
	const changed = samples[0]?.at ?? 0;
	const describe = (gap: Silence | undefined) =>
		gap
			? `${gap.duration.toFixed(1)}ms ${(gap.at - changed).toFixed(0)}ms into the window (${gap.missing.toFixed(1)}ms of it a dry ring)`
			: "none";
	for (const { at, duration } of report?.pauses ?? [])
		console.error(
			`  ${label}: audio thread paused ${duration.toFixed(0)}ms at +${((at - changed) / 1000).toFixed(2)}s`,
		);
	const explain = [handoff, steady].some((gap) => gap !== undefined && gap.duration > EXPLAIN_GAP_MS);
	await window.grade(() => {
		followed(samples, first, before, arrived, label);
		check(!!report?.rendered, "audio gap", () => `${label}: audio output replaced, suspended or tap failed`);
	}, explain);
	console.error(
		`  ${label}: ${before.audioRendition}:${before.audioTrack} ${before.audioCodec} ${before.audioSampleRate}Hz x${before.audioChannels} ` +
			`-> ${now.audioRendition}:${now.audioTrack} ${now.audioCodec} ${now.audioSampleRate}Hz x${now.audioChannels}, ` +
			`longest audio gap in the handoff ${describe(handoff)}, after it ${describe(steady)}`,
	);
}

// The checks behind followAudio, over the window it collected.
function followed(
	samples: Sample[],
	first: number,
	before: Sample,
	arrived: (sample: Sample, before: Sample) => boolean,
	label: string,
): void {
	check(
		first >= 0,
		label,
		() =>
			`the player never followed from ${before.audioRendition}:${before.audioTrack} ` +
			`(${before.audioCodec} ${before.audioSampleRate}Hz x${before.audioChannels}): ${JSON.stringify(samples.at(-1))}`,
	);
	check(
		samples.slice(first).every((sample) => arrived(sample, before)),
		label,
		() => "the player went back to the audio it had before the change",
	);
}

/** The audio renditions the player's catalog offers. Evaluates, so only after the player's gesture. */
function audioRenditions(player: Page): Promise<string[]> {
	return player
		.locator(SELECTORS.watch)
		.evaluate((el: MoqWatch) => Object.keys(el.broadcast.out.catalog.peek()?.audio?.renditions ?? {}));
}

/** Pin the player to an audio rendition by name, or back to its own choice. */
function targetAudio(player: Page, name: string | undefined): Promise<void> {
	return player
		.locator(SELECTORS.watch)
		.evaluate(
			(el: MoqWatch, name) => el.controls.audio.target.set(name === undefined ? undefined : { name }),
			name,
		);
}

/**
 * How far the speaker level may stray from the graph root's level times the volume.
 *
 * Both analysers sit in one context and are read in one tick, so they hold the same samples up to
 * the render quantum (128 frames, ~3ms) the two reads can straddle, against a 2048-frame window.
 */
const VOLUME_TOLERANCE = 0.1;

/** How long a volume change takes to land: the emitter's 200ms ramp, then a full analyser window. */
const VOLUME_SETTLE_MS = 200 + 50;

/**
 * Set the player's volume and check the speakers carry the graph root's level scaled by it.
 *
 * The probe's tone analyser hangs off the graph root, upstream of the emitter's private gain, so it
 * cannot see volume. The speaker tap (`src/instrument.ts`) sums what reaches the destination.
 */
async function checkVolume(player: Page, playerErrors: BrowserErrors, volume: number): Promise<void> {
	await player.locator(SELECTORS.watch).evaluate((el: MoqWatch, volume) => {
		el.volume = volume;
	}, volume);
	await sleep(VOLUME_SETTLE_MS);
	const label = `volume ${volume}`;
	const window = await observe(player, playerErrors, label, { ms: HELD_MS, media: false });
	const samples = window.samples;
	const ratios = samples
		.filter((s) => s.rms !== undefined && s.rms >= AUDIBLE_RMS && s.speakerRms !== undefined && !s.audioStalled)
		.map((s) => (s.speakerRms as number) / (s.rms as number));
	const median = percentile(ratios, 0.5);
	await window.grade(() => {
		check(
			ratios.length >= samples.length * AGREEMENT,
			"volume scales the output",
			() => `${label}: only ${ratios.length}/${samples.length} samples carried audio at the graph root`,
		);
		const off = ratios.filter((ratio) => Math.abs(ratio - volume) > VOLUME_TOLERANCE * Math.max(volume, 0.1));
		check(
			off.length <= ratios.length * (1 - AGREEMENT) && Math.abs(median - volume) <= VOLUME_TOLERANCE * volume,
			"volume scales the output",
			() =>
				`${label}: the speakers carried ${median.toFixed(3)} of the graph root's level (median), ` +
				`${off.length}/${ratios.length} samples outside ±${VOLUME_TOLERANCE * 100}%`,
		);
	});
	console.error(`  ${label}: speakers at ${median.toFixed(3)} of the graph root's level`);
}

// The capability page has its own context. Evaluation may grant activation there,
// but cannot unlock the measured fixture or player's audio graph.
const observed = new Map<Engine, { version: string; found: Capabilities }>();
async function capabilities(browser: Browser, engine: Engine, role: Role): Promise<void> {
	let record = observed.get(engine);
	if (!record) {
		const page = await browser.newPage();
		try {
			await page.route("**/*", (route) =>
				route.fulfill({ contentType: "text/html", body: "<!doctype html><title>Capabilities</title>" }),
			);
			await page.goto(server.origin);
			record = {
				version: browser.version(),
				found: await page.evaluate(probe, {
					sampleRate: SAMPLE_RATE,
					width: Pattern.WIDTH,
					height: Pattern.HEIGHT,
				}),
			};
			observed.set(engine, record);
		} finally {
			await page.close();
		}
		console.error(`=== engine capabilities: ${engine} ${record.version} ===`);
		for (const [name, ok] of Object.entries(record.found)) console.error(`  ${ok ? "yes" : "NO "} ${name}`);
		console.error(
			`  engine matrix: ${JSON.stringify({ engine, version: record.version, publisherMissing: missing(record.found, "publisher"), playerMissing: missing(record.found, "player") })}`,
		);
		if (engine === "webkit")
			console.error(
				"  Playwright WebKit is not Safari; Safari transport and device defects still need a manual run",
			);
	}
	const absent = missing(record.found, role);
	check(
		absent.length === 0,
		"capabilities",
		() => `${engine} ${record.version} cannot run ${role}: missing ${absent.join(", ")}`,
	);
}

const server = serve();

/**
 * The fixture publisher the player under test is watching, whose stalls {@link explainStalls}
 * reports beside the player's. A case that watches another fixture points this at it for its run.
 */
let sourcePage: Page | undefined;
const browsers: Browser[] = [];

// One browser per role. Chromium's default autoplay behavior varies with engagement and when the
// graph is built, so require a gesture in this QA run. Pages in one browser share a renderer
// scheduler, and the one that is not frontmost is throttled and reported hidden.
async function browserFor(role: Role, args: string[] = []): Promise<Browser> {
	const engine = role === "publisher" ? publisherEngine : playerEngine;
	console.error(`=== launching ${engine} ${role} ===`);
	// Chromium barely advances on the private PulseAudio sink interop.sh starts for Firefox on
	// Linux. Elsewhere leave output at its default. Headless Playwright already passes --mute-audio.
	const output = process.platform === "linux" ? ["--disable-audio-output"] : [];
	const browser = await launch(
		engine === "chromium" ? ["--autoplay-policy=document-user-activation-required", ...output, ...args] : [],
		engine,
	);
	browsers.push(browser);
	await capabilities(browser, engine, role);
	return browser;
}

/** How a subscriber page is set up. */
type SubscriberProps = {
	muted?: boolean;
	/** Start a Playwright trace. Defaults to true. */
	trace?: boolean;
	/** The player's `delay` attribute, when not its adaptive default. */
	delay?: string;
	/** Pin the reader independently of the identity-aware publishers. */
	versions?: string;
	/** The player's `echo` attribute: the name it publishes feedback under where the catalog solicits it. */
	echo?: string;
};

/** Open a subscriber page and wait for the player to start sampling. Never reloads. */
async function subscriber(
	broadcast: string,
	label: string,
	{ muted = false, trace = true, delay, versions, echo }: SubscriberProps = {},
): Promise<[Page, BrowserErrors]> {
	// visible="always" because the window is never frontmost in a headless run, and the default
	// policy would stop downloading video and leave the canvas black.
	const params: Record<string, string> = {
		url: relayFor(playerEngine),
		broadcast,
		visible: "always",
		muted: String(muted),
	};
	if (delay !== undefined) params.delay = delay;
	if (versions !== undefined) params.versions = versions;
	if (echo !== undefined) params.echo = echo;
	const [page, errors] = await open(
		await browserFor("player"),
		pageUrl(server.origin, "subscribe", params),
		label,
		trace,
	);
	await waitForWatch(page);
	return [page, errors];
}

/** The name the cold-start player publishes its feedback under. */
const ECHO_NAME = "player";

/**
 * Where the fixture solicits feedback for `broadcast`: a sibling path of its own, so concurrent runs
 * against one relay never read each other's viewers. Resolved like a URL, so from a root-level
 * broadcast this names a root-level prefix.
 */
const feedbackPath = (broadcast: string) => `${broadcast.replace(/\.hang$/, "")}-viewers`;

/**
 * Read the player's feedback back through the Rust CLI's `export echo`, piped into `interop-echo`,
 * which parses each snapshot as `hang::echo::Snapshot`. So a break in either side's feedback
 * format, the browser's writer or Rust's schema, fails here. Every rendition the player reads has
 * to be reported under its catalog ID, with frames received and decoded advancing.
 */
async function checkFeedback(player: Page, prefix: string): Promise<void> {
	console.error("=== viewer feedback ===");
	const renditions = await player.locator(SELECTORS.watch).evaluate((el: MoqWatch) => {
		const catalog = el.broadcast.out.catalog.peek();
		return [...Object.keys(catalog?.video?.renditions ?? {}), ...Object.keys(catalog?.audio?.renditions ?? {})];
	});
	check(
		renditions.length === 2,
		"feedback renditions",
		() => `expected one video and one audio rendition: ${renditions}`,
	);

	// moq-cli takes the token on its own flag, so it rides SETUP where the version carries one.
	const address = new URL(relay);
	const token = address.searchParams.get("jwt");
	address.searchParams.delete("jwt");
	const connect = ["--connect", address.toString(), ...(token ? ["--connect-token", token] : [])];
	const expected = `${prefix}/${ECHO_NAME}.echo`;
	const reader = Bun.spawn([values.moq as string, ...connect, "--broadcast", prefix, "export", "echo"], {
		stdout: "pipe",
		stderr: "inherit",
	});
	let checker: Bun.Subprocess<ReadableStream, "pipe", "pipe"> | undefined;
	let timer: Timer | undefined;
	const deadline = new Promise<"timeout">((resolve) => {
		timer = setTimeout(() => resolve("timeout"), timeoutMs);
	});
	try {
		const spawned = Bun.spawn([values["echo-check"] as string, expected, ...renditions], {
			stdin: reader.stdout,
			stdout: "pipe",
			stderr: "pipe",
		});
		checker = spawned;
		const exited = await Promise.race([spawned.exited, deadline]);
		check(exited === 0, "viewer feedback", () =>
			exited === "timeout"
				? `no two advancing snapshots from ${expected} reported every rendition (${renditions}) decoding within ${timeoutMs} ms`
				: `interop-echo exited ${exited}`,
		);
		console.error(`  ${(await new Response(spawned.stdout).text()).trim()}`);
	} finally {
		clearTimeout(timer);
		checker?.kill();
		reader.kill();
		await Promise.all([checker?.exited, reader.exited]);
		const errors = checker ? (await new Response(checker.stderr).text()).trim() : "";
		if (errors) console.error(errors);
	}
}

// A real click, so the page carries user activation. Every audio path is gated on it.
const gesture = (page: Page) => page.mouse.click(1, 1);

/** A denied browser permission is visible, silent to discovery, and revives on a later grant. */
async function captureDenial(broadcast: string): Promise<void> {
	console.error("=== capture denial and grant ===");
	const [viewer, viewerErrors] = await subscriber(broadcast, "capture viewer", { muted: true });
	const [publisher, publisherErrors] = await open(
		await browserFor("publisher", ["--use-fake-device-for-media-stream"]),
		pageUrl(server.origin, "publish", { url: relayFor(publisherEngine), broadcast }),
		"capture publisher",
		false,
		{ permissions: [] },
	);

	const denied = await waitFor(publisher, publisherErrors, readCaptureState, {
		deadline: Date.now() + timeoutMs,
		assertion: "capture denial is visible",
		description: "both refused capture sources to report NotAllowedError",
		predicate: (state) => state.videoError === "NotAllowedError" && state.audioError === "NotAllowedError",
	});
	check(
		!denied.videoActive && !denied.audioActive,
		"capture denial holds publication",
		() => `denied capture exposed media: ${JSON.stringify(denied)}`,
	);

	// A viewer reports "connecting" until its session could have seen an announcement, which says
	// nothing about whether the broadcast is absent, so the window opens once it can tell.
	await waitForState(viewer, viewerErrors, {
		deadline: Date.now() + timeoutMs,
		assertion: "capture denial holds publication",
		description: "the capture viewer's session to connect",
		predicate: (state) => state.broadcastStatus !== "connecting",
	});
	const absent = await collect(viewer, viewerErrors, 1000);
	const seen = absent.find(
		(state) =>
			state.broadcastActive || state.broadcastStatus !== "offline" || state.hasAudio || state.videoFrames > 0,
	);
	check(
		absent.length > 0 && seen === undefined,
		"capture denial holds publication",
		() => `a viewer saw a partial or announced broadcast: ${JSON.stringify(seen ?? absent.at(-1))}`,
	);

	await publisher.context().grantPermissions(["camera"]);
	const partial = await waitFor(publisher, publisherErrors, readCaptureState, {
		deadline: Date.now() + timeoutMs,
		assertion: "partial capture is withheld",
		description: "camera capture while microphone permission remains denied",
		predicate: (state) => state.videoActive && state.audioError === "NotAllowedError",
	});
	check(!partial.audioActive, "partial capture is withheld", () => JSON.stringify(partial));
	const withheld = await collect(viewer, viewerErrors, 1000);
	check(
		withheld.every(
			(state) => !state.broadcastActive && state.broadcastStatus === "offline" && state.videoFrames === 0,
		),
		"partial capture is withheld",
		() => `viewer saw a video-only broadcast despite microphone denial: ${JSON.stringify(withheld.at(-1))}`,
	);

	await publisher.context().grantPermissions(["camera", "microphone"]);
	await waitFor(publisher, publisherErrors, readCaptureState, {
		deadline: Date.now() + timeoutMs,
		assertion: "capture grant recovers",
		description: "camera and microphone to capture after permission changes without a reload",
		predicate: (state) => state.videoActive && state.audioActive && !state.videoError && !state.audioError,
	});
	await waitForState(viewer, viewerErrors, {
		deadline: Date.now() + timeoutMs,
		assertion: "capture grant announces",
		description: "the previously absent broadcast to announce and encode video",
		predicate: (state) => state.broadcastActive && state.videoFrames > 0,
	});
	const navigations = await publisher.evaluate(() => performance.getEntriesByType("navigation").length);
	check(navigations === 1, "capture grant recovers", () => `publisher reloaded ${navigations} times`);
	console.error("  refused capture stayed absent, then both tracks captured and encoded after grant without reload");
}

let failure: Error | undefined;
// Set when the selected cases cannot run on this host, which is neither a pass nor a failure.
let skipped = false;
try {
	const broadcast = values.broadcast ?? `media-${process.pid}.hang`;

	// ── publisher ────────────────────────────────────────────────────────────
	// Only the fixture's cases read these, and none of them can be selected with a native publisher.
	let publisher!: Page;
	let publisherErrors!: BrowserErrors;
	if (native) {
		console.error(`=== native publisher: ${broadcast} ===`);
	} else {
		const browser = await browserFor("publisher");
		const aac = AAC_CASES.filter(wants);
		if (aac.length > 0 && !observed.get(publisherEngine)?.found["encode mp4a.40.2"]) {
			console.error(
				`SKIP ${aac.join(", ")}: the ${publisherEngine} ${browser.version()} publisher cannot encode AAC (no platform encoder)`,
			);
			skipped = true;
			throw new Error("skipped");
		}
		const params: Record<string, string> = { url: relayFor(publisherEngine), broadcast, fault };
		if (wants("feedback")) params["echo-path"] = feedbackPath(broadcast);
		[publisher, publisherErrors] = await open(browser, pageUrl(server.origin, "fixture", params), "fixture");
		sourcePage = publisher;

		console.error("=== publisher readiness ===");
		const beforePublisherGesture = await readFixtureState(publisher);
		check(
			beforePublisherGesture.audioState === "suspended" && beforePublisherGesture.frameId < 0,
			"publisher gesture gate",
			() => `fixture started without a gesture: ${JSON.stringify(beforePublisherGesture)}`,
		);
		console.error("  fixture graph suspended before a click under document activation policy");

		await gesture(publisher);
		const ready = await waitForFixture(publisher, publisherErrors, {
			deadline: Date.now() + timeoutMs,
			assertion: "publisher readiness",
			description: "the fixture to announce a video and audio catalog and start its clock",
			predicate: (state) => state.ready && state.frameId > 0,
		});
		console.error(`  announced ${broadcast}, painting from frame ${ready.frameId}`);

		// The fixture must capture the way the probe says production would on this engine. Only the
		// <video> fallback announces itself, so a fallback taken by mistake, or a missed one, fails here.
		const publisherCapture = capturePath(observed.get(publisherEngine)?.found ?? {});
		const fellBack = publisherErrors.warnings.some((warning) => warning.includes(CAPTURE_FALLBACK_WARNING));
		check(
			fellBack === (publisherCapture === "element"),
			"capture path",
			() =>
				`probed ${publisherCapture} capture, but the fixture ${fellBack ? "fell back" : "did not fall back"} to <video>`,
		);
		console.error(`  captured through the ${publisherCapture} path`);
	}

	// ── cold start ───────────────────────────────────────────────────────────
	// No reload anywhere below. The publisher is known ready, so a subscriber that needs a second
	// page load to find the broadcast is an initialization bug, not a race.
	console.error("=== cold start ===");
	// No trace yet. DOM snapshots evaluate with a user gesture, and the player's graph is built
	// after the first of those, so Chromium would start it running and the gate below would fail.
	let [player, playerErrors] = await subscriber(broadcast, "player", {
		trace: false,
		echo: wants("feedback") ? ECHO_NAME : undefined,
	});

	// Video has to reach the canvas with no gesture at all: only audio is ever gated.
	const first = await waitForState(player, playerErrors, {
		deadline: Date.now() + timeoutMs,
		assertion: "cold start presents video",
		description: "the first presented fixture frame",
		predicate: (state) => state.frameId !== undefined,
	});
	const beforePlayerGesture = await waitForState(player, playerErrors, {
		deadline: Date.now() + timeoutMs,
		assertion: "player gesture gate",
		description: "the player audio graph to exist before a gesture",
		predicate: (state) => state.audioContext !== undefined,
	});
	// WebKit reports a context it has not started as "interrupted", outside the standard states.
	check(
		!beforePlayerGesture.userActivated &&
			(beforePlayerGesture.audioContext === "suspended" || beforePlayerGesture.audioContext === "interrupted") &&
			beforePlayerGesture.toneStep === undefined,
		"player gesture gate",
		() => `player audio ran without a gesture: ${JSON.stringify(beforePlayerGesture)}`,
	);
	console.error(`  presented frame ${first.frameId} before any gesture; player audio stayed suspended`);

	// The context already exists and is suspended. A snapshot sets sticky activation but does not
	// resume it; pointerdown still has to.
	await startTrace(player, "player");
	await gesture(player);
	// Deliberately does not wait for a tone: whether audio actually carries the fixture is what
	// assertMedia measures, so silence has to fail there rather than time out here.
	await waitForState(player, playerErrors, {
		deadline: Date.now() + timeoutMs,
		assertion: "gesture starts audio",
		description: "the audio graph to resume after a user gesture",
		predicate: (state) => state.audioContext === "running",
	});

	// @moq/publish declares its longest GOP, the fixture's keyframe interval over its 20 ms audio
	// groups, as the join interval an HLS export numbers segments on. A native publisher measures
	// its own.
	if (!native) {
		const interval = await player
			.locator(SELECTORS.watch)
			.evaluate((el: MoqWatch) => el.broadcast.out.catalog.peek()?.sync?.interval);
		check(
			interval === KEYFRAME_INTERVAL_MS,
			"declared join interval",
			() => `the catalog declares sync.interval ${interval}, not ${KEYFRAME_INTERVAL_MS}`,
		);
	}

	if (values.focused) {
		console.error("  focused case run: cold-start grading and unrelated cases are not selected");
		await waitForState(player, playerErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "playback starts",
			description: "the audio buffer to fill before the selected lifecycle case",
			predicate: (state) => state.audioContext === "running" && !state.audioStalled,
		});
	} else {
		const coldStart = measurePlayback(player, playerErrors, "cold start");
		// A stall nobody induced must not satisfy the control aimed at the one below.
		await (fault === "stall-video" ? relabel("stall baseline", coldStart) : coldStart);
	}
	if (fault === "stall-video") {
		console.error("=== induced video stall ===");
		const before = (await readPlayerState(player)).quality.video;
		await command(publisher, "stallVideo");
		const induced = await observe(player, playerErrors, "induced video stall");
		// Both counters have to rise, and the verdict follow them. The clean-playback check then fails on them, as required.
		await induced.grade(() =>
			check(
				induced.samples.some(
					({ quality }) =>
						(quality.video?.stalls ?? 0) > (before?.stalls ?? 0) &&
						(quality.video?.stalledMs ?? 0) > (before?.stalledMs ?? 0) &&
						(quality.verdict === "degraded" || quality.verdict === "unhealthy"),
				),
				"induced stall verdict",
				() => `no degraded verdict followed the stall: ${JSON.stringify(induced.samples.at(-1)?.quality)}`,
			),
		);
	}

	// Before any lifecycle case changes what the player reads.
	if (wants("feedback")) await checkFeedback(player, feedbackPath(broadcast));

	// A codec changes decoder identity; a VP8 resize does not. Measure through each
	// transition, then keep checking pixels after its first new-generation picture.
	if (wants("rename")) {
		console.error("=== codec identity and coded-size changes ===");
		// Each transition paints the next generation.
		let generation = 0;

		const rename = async () => {
			const before = await readPlayerState(player);
			const target = before.videoCodec?.startsWith("vp8") ? "vp09" : "vp8";
			const marked = ++generation;
			await command(publisher, "changeVideoCodec");
			const change = await observe(player, playerErrors, "codec rename");
			const changed = change.samples;
			const first = changed.findIndex(
				(sample) =>
					sample.generation === marked &&
					sample.videoCodec?.startsWith(target) &&
					sample.videoTrack !== before.videoTrack,
			);
			await change.grade(() => {
				check(
					first >= 0,
					"codec rename",
					() => `no renamed ${target} picture: ${JSON.stringify(changed.at(-1))}`,
				);
				check(
					changed
						.slice(first)
						.every((sample) => sample.frameId === undefined || sample.generation === marked),
					"old track picture",
					() => "a pre-switch picture appeared after the new codec's first picture",
				);
			});
			await measurePlayback(player, playerErrors, "after codec rename");
		};

		// VP8 has no level in its codec string, so growing past the ceiling keeps its track.
		const resize = async () => {
			const before = await readPlayerState(player);
			const marked = ++generation;
			await command(publisher, "resizeVideo");
			const resize = await observe(player, playerErrors, "coded-size growth");
			const resized = resize.samples;
			const grown = resized.findIndex(
				(sample) =>
					sample.generation === marked &&
					sample.frameWidth === Pattern.WIDTH * 2 &&
					sample.frameHeight === Pattern.HEIGHT * 2 &&
					sample.videoCodedWidth === Pattern.WIDTH * 2 &&
					sample.videoCodedHeight === Pattern.HEIGHT * 2,
			);
			await resize.grade(() => {
				check(
					grown >= 0,
					"coded-size growth",
					() => `no larger presented picture: ${JSON.stringify(resized.at(-1))}`,
				);
				check(
					resized.every(
						(sample) => sample.videoTrack === before.videoTrack && sample.videoCodec?.startsWith("vp8"),
					),
					"resize keeps identity",
					() => `VP8 resize changed track: ${JSON.stringify(resized.at(-1))}`,
				);
				check(
					resized
						.slice(grown)
						.every((sample) => sample.frameId === undefined || sample.generation === marked),
					"old track picture",
					() => "a pre-resize picture appeared after the first larger picture",
				);
			});
			await measurePlayback(player, playerErrors, "after coded-size growth");
		};

		// Rename onto VP8 and resize it, or, when default selection already chose VP8 (Firefox), resize
		// it first and then rename onto VP9.
		if ((await readPlayerState(player)).videoCodec?.startsWith("vp8")) {
			await resize();
			await rename();
		} else {
			await rename();
			await resize();
		}
	}

	// ── pause and resume ─────────────────────────────────────────────────────
	if (wants("pause")) {
		console.error("=== pause and resume ===");
		await pause(player);
		await waitForState(player, playerErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "pause takes effect",
			description: "the player to report itself paused",
			predicate: (state) => state.paused && state.controlLabel === "Play",
		});

		// The frame the pause settled on, not the one showing when the flag flipped: a frame already
		// scheduled for presentation still lands, and that is one frame, not playback continuing.
		const paused = await waitFrozen(
			player,
			playerErrors,
			"pause holds the picture",
			"the presented frame never settled after pausing",
		);

		const held = await collect(player, playerErrors, HELD_MS);
		const moved = held.filter((s) => s.frameId !== undefined && s.frameId !== paused);
		check(
			moved.length === 0,
			"pause holds the picture",
			() => `presented frame moved from ${paused} to ${moved[moved.length - 1]?.frameId} while paused`,
		);
		check(
			held[held.length - 1]?.painted === true,
			"pause holds the picture",
			() => `pause cleared the preview frame: ${JSON.stringify(held[held.length - 1])}`,
		);

		await player.locator(SELECTORS.ui).locator(SELECTORS.centerPlay).click();
		const resumed = await waitForState(player, playerErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "resume takes effect",
			description: `the presented frame to move past the ${paused} the pause held`,
			predicate: (state) => !state.paused && (state.frameId ?? 0) > paused,
		});
		console.error(`  resumed ${(resumed.frameId ?? 0) - paused} frames past the pause`);
		await measurePlayback(player, playerErrors, "after resume");
	}

	// ── disable and re-enable the video rendition ────────────────────────────
	// A disabled rendition stays in the catalog with `enabled: false`. The player deselects it and
	// shows black instead of freezing on the last picture, then picks it up again once re-enabled.
	if (wants("disable")) {
		console.error("=== disable and enable video ===");
		const before = await readPlayerState(player);
		await command(publisher, "disableVideo");
		await waitForFixture(publisher, publisherErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "disable keeps the rendition",
			description: "the fixture to publish its video rendition with enabled: false and stop encoding",
			predicate: (state) => !state.videoEnabled && !state.videoActive,
		});
		await waitForState(player, playerErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "disable blanks the picture",
			description: `the canvas to go black instead of holding frame ${before.frameId}`,
			predicate: (state) => !state.painted,
		});
		const blank = await collect(player, playerErrors, HELD_MS);
		const lit = blank.filter((s) => s.painted);
		check(
			lit.length === 0,
			"disable blanks the picture",
			() => `the canvas showed a picture again while disabled: ${JSON.stringify(lit[0])}`,
		);

		await command(publisher, "enableVideo");
		const resumed = await waitForState(player, playerErrors, {
			deadline: Date.now() + timeoutMs,
			assertion: "enable resumes playback",
			description: `the presented frame to move past the ${before.frameId} showing before the disable`,
			predicate: (state) => (state.frameId ?? 0) > (before.frameId ?? 0),
		});
		console.error(`  black while disabled, then resumed at frame ${resumed.frameId}`);
		await measurePlayback(player, playerErrors, "after enable");
	}

	// ── unsubscribe and rejoin ───────────────────────────────────────────────
	if (wants("rejoin")) {
		console.error("=== unsubscribe and rejoin ===");
		await player.locator(SELECTORS.watch).evaluate((el) => el.setAttribute("name", "media-nowhere.hang"));
		const left = await waitFrozen(
			player,
			playerErrors,
			"unsubscribe stops playback",
			"the player kept presenting a broadcast it no longer subscribes to",
		);

		await player.locator(SELECTORS.watch).evaluate((el, name) => el.setAttribute("name", name), broadcast);
		await waitForState(player, playerErrors, {
			deadline: Date.now() + timeoutMs,
			assertion: "rejoin resumes playback",
			description: `the presented frame to move past the ${left} it stopped on`,
			predicate: (state) => (state.frameId ?? 0) > left,
		});
		await waitForLive(publisher, publisherErrors, player, playerErrors, "rejoin reaches live");
		await measurePlayback(player, playerErrors, "after rejoin");
	}

	// ── detach and reattach ──────────────────────────────────────────────────
	if (wants("detach")) {
		console.error("=== detach and reattach ===");
		const busy = await readPlayerState(player);
		// Its own assertion name, not "resource baseline": the leaked-session control expects that one
		// to fail, so sharing it would let broken instrumentation satisfy the control without the
		// leaking detach ever running.
		check(
			busy.resources.transports + busy.resources.sockets > 0 && busy.resources.audioContexts > 0,
			"resource instrumentation",
			() => `the player holds nothing to release while playing: ${JSON.stringify(busy.resources)}`,
		);

		if (values.leak) {
			await command(player, "startLeak");
			await waitForResources(player, playerErrors, {
				deadline: Date.now() + SETTLE_MS,
				assertion: "resource instrumentation",
				description: `the deliberately leaked player to open another audio graph beyond ${JSON.stringify(busy.resources)}`,
				predicate: (r) => leakedPlayerStarted(busy.resources, r),
			});
		}
		await detach(player, playerErrors, busy.resources);
		console.error("  detach released every session, audio graph, and worker");

		await command(player, "reattach");
		await waitForLive(publisher, publisherErrors, player, playerErrors, "reattach reaches live", true);
		await measurePlayback(player, playerErrors, "after reattach");
	}

	// These publishers overlap: neither a successful new picture nor fallback
	// can be explained by the incumbent timing out or closing its session.
	if (wants("replacement")) {
		// The section runs three media pages of its own, so the lifecycle pair idles through it: a
		// 4-vCPU runner decoding in software starved all five past the switch bound at once. The
		// fixture's video encodes with or without a subscriber, so detaching the player is not enough.
		const busy = await readPlayerState(player);
		await detach(player, playerErrors, busy.resources);
		await command(publisher, "disableVideo");
		await waitForFixture(publisher, publisherErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "lifecycle fixture idles",
			description: "the lifecycle fixture to stop encoding video for the replacement section",
			predicate: (state) => !state.videoActive,
		});
		const sourceBrowser = await browserFor("publisher");
		for (const version of replacementVersions) {
			console.error(`=== live replacement and fallback: ${version} ===`);
			const name = `replacement-${version}-${process.pid}.hang`;
			const [old, oldErrors] = await open(
				sourceBrowser,
				pageUrl(server.origin, "fixture", {
					url: relayFor(publisherEngine),
					broadcast: name,
					versions: "moq-lite-07",
					generation: "0",
				}),
				`old-${version}`,
			);
			sourcePage = old;
			let next: Page | undefined;
			let viewer: Page | undefined;
			try {
				await gesture(old);
				await waitForFixture(old, oldErrors, {
					deadline: Date.now() + timeoutMs,
					assertion: "incumbent ready",
					description: "the incumbent catalog and clock",
					predicate: (s) => s.ready && s.frameId > 0,
				});
				const [watch, watchErrors] = await subscriber(name, `replacement-${version}`, {
					versions: version,
					delay: `${REPLACEMENT_DELAY_MS}ms`,
				});
				viewer = watch;
				await gesture(watch);
				const first = await waitForState(watch, watchErrors, {
					deadline: Date.now() + timeoutMs,
					assertion: "incumbent plays",
					description: "the incumbent's marked pixels",
					predicate: (s) => s.generation === 0 && !s.audioStalled,
				});
				// Every route carries an identity: lite-07 names the publisher's, and an older wire's
				// session mints one for the announcement.
				check(first.broadcastIdentity !== undefined, "the route carries an identity", () =>
					JSON.stringify(first),
				);
				const before = await readFixtureState(old);
				const [replacement, replacementErrors] = await open(
					sourceBrowser,
					pageUrl(server.origin, "fixture", {
						url: relayFor(publisherEngine),
						broadcast: name,
						versions: "moq-lite-07",
						generation: "1",
					}),
					`new-${version}`,
				);
				next = replacement;
				sourcePage = replacement;
				await gesture(replacement);
				const { readyAt: ready } = await waitForFixture(replacement, replacementErrors, {
					deadline: Date.now() + timeoutMs,
					assertion: "replacement ready",
					description: "the replacement catalog and clock",
					predicate: (s) => s.ready && s.frameId > 0,
				});
				// The page shares the host clock, so timing from its own readiness skips the driver's poll lag.
				if (ready === undefined) throw new Error("a ready fixture reports when it became ready");
				const switched = await waitForState(watch, watchErrors, {
					deadline: ready + SWITCH_MS,
					assertion: "live replacement plays",
					description: `the new run's picture and synchronized tone within ${SWITCH_MS}ms while its incumbent stays open`,
					predicate: (s) => s.generation === 1 && !s.audioStalled && playsInSync(s),
				});
				const replacementMs = Date.now() - ready;
				check(switched.broadcastIdentity !== first.broadcastIdentity, "replacement has a fresh identity", () =>
					JSON.stringify(switched),
				);
				const during = await collect(watch, watchErrors, WINDOW_MS);
				check(
					during.every((s) => s.frameId === undefined || s.generation === 1),
					"old run never splices",
					() => JSON.stringify(during.filter((s) => s.frameId !== undefined && s.generation !== 1)),
				);
				await measurePlayback(watch, watchErrors, `replacement ${version}`);
				const held = await readFixtureState(old);
				check(held.ready && held.frameId > before.frameId, "incumbent stays live", () => JSON.stringify(held));
				const withdrawn = Date.now();
				await command(replacement, "stop");
				sourcePage = old;
				const back = await waitForState(watch, watchErrors, {
					deadline: withdrawn + SWITCH_MS,
					assertion: "live incumbent fallback plays",
					description: `the still-live older run's picture and synchronized tone within ${SWITCH_MS}ms of the newest withdrawing`,
					predicate: (s) => s.generation === 0 && !s.audioStalled && playsInSync(s),
				});
				const fallbackMs = Date.now() - withdrawn;
				// Only lite-07 carries the incumbent's identity back; an older wire's session mints a
				// fresh one for the incumbent's new announcement.
				if (version === "moq-lite-07")
					check(back.broadcastIdentity === first.broadcastIdentity, "fallback keeps incumbent identity", () =>
						JSON.stringify(back),
					);
				else
					check(
						back.broadcastIdentity !== switched.broadcastIdentity,
						"fallback leaves the replacement",
						() => JSON.stringify(back),
					);
				await measurePlayback(watch, watchErrors, `fallback ${version}`);
				console.error(
					`  ${version}: replacement ${replacementMs}ms, fallback ${fallbackMs}ms, bound ${SWITCH_MS}ms`,
				);
			} finally {
				sourcePage = publisher;
				await viewer?.context().close();
				await next?.context().close();
				await old.context().close();
			}
		}
		await command(publisher, "enableVideo");
		await command(player, "reattach");
		await waitForLive(publisher, publisherErrors, player, playerErrors, "lifecycle player returns", true);
	}

	// ── publisher stop and same-path republish ───────────────────────────────
	if (wants("republish")) {
		console.error("=== stop and republish ===");
		const before = await readPlayerState(player);
		await command(publisher, "stop");
		await waitFrozen(
			player,
			playerErrors,
			"playback stops with the publisher",
			"the player kept presenting new frames after the publisher went away",
		);

		await command(publisher, "start");
		// The restarted fixture paints from zero again, so a recovered player is one presenting a
		// frame from before the stop: proof it followed the new announcement rather than a cache.
		const recovered = await waitForState(player, playerErrors, {
			deadline: Date.now() + timeoutMs,
			assertion: "republish serves the new stream",
			description: `a presented frame below the ${before.frameId} reached before the publisher stopped`,
			predicate: (state) => state.frameId !== undefined && state.frameId < (before.frameId ?? 0),
		});
		console.error(`  recovered at frame ${recovered.frameId}, restarted from ${before.frameId}`);
		await measurePlayback(player, playerErrors, "after republish");
	}

	// ── late join ────────────────────────────────────────────────────────────
	// A fresh page against a broadcast that has been running for a while, after a demand gap. The
	// relay may hand over the GOP from before the gap, so the first frame can be stale; the player
	// has to show it promptly and then fast-forward to live rather than replay what it missed.
	if (wants("late-join")) {
		console.error("=== late join ===");
		await player.close();
		[player, playerErrors] = await subscriber(broadcast, "latecomer", {
			delay: values.lag ? LAGGED_DELAY : undefined,
		});
		const joined = Date.now();
		await gesture(player);

		const shown = await waitForState(player, playerErrors, {
			deadline: joined + LATE_START_MS,
			assertion: "late join shows video",
			description: `a presented fixture frame within ${LATE_START_MS}ms of the latecomer loading`,
			predicate: (state) => state.frameId !== undefined,
		});
		const startMs = Date.now() - joined;

		const live = await waitForLive(publisher, publisherErrors, player, playerErrors, "late join reaches live");
		console.error(
			`  showed frame ${shown.frameId} after ${startMs}ms, ${framesToMs(live.first)}ms behind the fixture; ` +
				`live ${live.after}ms later, ${framesToMs(live.lag)}ms behind`,
		);
		await measurePlayback(player, playerErrors, "late join");
	}

	// ── audio format changes ─────────────────────────────────────────────────
	// A rate or channel-count change re-mints the audio rendition's track; the player has to follow
	// it without its audio stalling or slipping out of sync with the picture.
	if (wants("audio-format")) {
		await followAudio(
			player,
			playerErrors,
			"audio sample-rate change",
			() => command(publisher, "changeAudioRate"),
			(s, before) => s.audioSampleRate === CHANGED_SAMPLE_RATE && s.audioTrack !== before.audioTrack,
		);
		await measurePlayback(player, playerErrors, "after sample-rate change");
		await followAudio(
			player,
			playerErrors,
			"audio channel-count change",
			() => command(publisher, "changeAudioChannels"),
			(s, before) => s.audioChannels === 2 && s.audioTrack !== before.audioTrack,
		);
		await measurePlayback(player, playerErrors, "after channel-count change");
	}

	if (wants("audio-codec")) {
		await followAudio(
			player,
			playerErrors,
			"audio codec change",
			() => command(publisher, "changeAudioCodec"),
			(s, before) => s.audioCodec?.startsWith("mp4a") === true && s.audioTrack !== before.audioTrack,
		);
		await measurePlayback(player, playerErrors, "after audio codec change");
	}

	// ── audio rendition switch ───────────────────────────────────────────────
	// The fixture adds a second rendition of the same tone; a native publisher already sends one per
	// codec, so there the switch also changes codec.
	if (wants("audio-switch")) {
		if (!native) await command(publisher, "addAudioRendition");
		const renditions = await waitFor(player, playerErrors, audioRenditions, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "audio rendition switch",
			description: "a second audio rendition in the player's catalog",
			predicate: (names) => names.length >= 2,
		});
		const from = (await readPlayerState(player)).audioRendition;
		const to = native ? renditions.find((name) => name !== from) : ALT_AUDIO;
		if (to === undefined || from === undefined) throw new Error(`no rendition to switch to from ${from}`);
		for (const [name, back] of [
			[to, false],
			[from, true],
		] as const) {
			await followAudio(
				player,
				playerErrors,
				back ? "audio rendition switch back" : "audio rendition switch",
				() => targetAudio(player, name),
				(s) => s.audioRendition === name,
			);
		}
		await targetAudio(player, undefined);
		if (!native) await command(publisher, "removeAudioRendition");
		await measurePlayback(player, playerErrors, "after audio rendition switch");
	}

	// ── mute and volume ──────────────────────────────────────────────────────
	// Graded where samples reach the speakers, after the player's own gain: the graph root the other
	// cases read sits upstream of it.
	if (wants("mute-volume")) {
		console.error("=== mute and volume ===");
		await checkVolume(player, playerErrors, 1);
		await checkVolume(player, playerErrors, 0.25);

		await player.locator(SELECTORS.watch).evaluate((el: MoqWatch) => {
			el.muted = true;
		});
		await sleep(VOLUME_SETTLE_MS);
		const muted = await collect(player, playerErrors, HELD_MS);
		const loud = muted.filter((s) => (s.speakerRms ?? 0) >= AUDIBLE_RMS);
		check(
			muted.length > 0 && loud.length === 0,
			"mute silences the output",
			() =>
				`${loud.length}/${muted.length} muted samples reached the speakers, up to ${Math.max(...loud.map((s) => s.speakerRms ?? 0)).toFixed(3)} rms`,
		);
		const shown = muted.filter((s) => s.frameId !== undefined);
		check(
			shown.length >= 2 && (shown.at(-1)?.frameId ?? 0) > (shown[0].frameId ?? 0),
			"mute keeps the picture playing",
			() => `the picture stopped while muted: ${JSON.stringify(muted.at(-1))}`,
		);

		await player.locator(SELECTORS.watch).evaluate((el: MoqWatch) => {
			el.muted = false;
			el.volume = 0.5;
		});
		await waitForState(player, playerErrors, {
			deadline: Date.now() + SETTLE_MS,
			assertion: "unmute restores the output",
			description: "the tone to reach the speakers again after unmuting",
			predicate: (s) => (s.speakerRms ?? 0) >= AUDIBLE_RMS,
		});
		console.error(`  muted: speakers silent for ${muted.length} samples while the picture kept playing`);
		await measurePlayback(player, playerErrors, "after unmute");
	}

	// ── browser AAC publish ──────────────────────────────────────────────────
	// The fixture publishing AAC from its first frame, on a broadcast of its own.
	if (wants("aac")) {
		console.error("=== AAC publish ===");
		const name = `${broadcast}-aac.hang`;
		const [source, sourceErrors] = await open(
			await browserFor("publisher"),
			pageUrl(server.origin, "fixture", {
				url: relayFor(publisherEngine),
				broadcast: name,
				"audio-codec": "aac",
			}),
			"aac-fixture",
		);
		sourcePage = source;
		let viewer: Page | undefined;
		try {
			await gesture(source);
			await waitForFixture(source, sourceErrors, {
				deadline: Date.now() + timeoutMs,
				assertion: "AAC publish",
				description: "the AAC fixture to announce an AAC audio catalog and start its clock",
				predicate: (s) => s.ready && s.frameId > 0 && s.audio.audio?.codec.startsWith("mp4a") === true,
			});
			const [watch, watchErrors] = await subscriber(name, "aac-player");
			viewer = watch;
			await gesture(watch);
			await waitForState(watch, watchErrors, {
				deadline: Date.now() + timeoutMs,
				assertion: "AAC publish",
				description: "the player to select the AAC rendition",
				predicate: (s) => s.audioCodec?.startsWith("mp4a") === true,
			});
			await measurePlayback(watch, watchErrors, "AAC publish");
		} finally {
			sourcePage = publisher;
			await viewer?.context().close();
			await source.context().close();
		}
	}

	if (wants("capture-denial")) await captureDenial(`${broadcast}-capture.hang`);
} catch (err) {
	if (!skipped) failure = err instanceof Error ? err : new Error(String(err));
}

// The verdict decides whether the trace is evidence: a negative control passes by failing, so a
// caught error alone is not a failure.
let code = 0;
if (skipped) {
	code = SKIPPED;
} else if (expectFail !== undefined) {
	// A negative control. The run has to fail, and fail on the assertion it was aimed at: a pass, or
	// a failure somewhere else, both mean the assertion does not measure what it claims to.
	if (!failure) {
		console.error(`negative control passed, but it must fail on "${expectFail}"`);
		code = 1;
	} else if (!(failure instanceof Failure) || failure.assertion !== expectFail) {
		console.error(`negative control was aimed at "${expectFail}" but broke elsewhere: ${failure.message}`);
		code = 1;
	} else {
		console.error(`negative control failed as required: ${failure.message}`);
	}
} else if (failure) {
	console.error(`FAIL ${failure.message}`);
	code = 1;
} else {
	console.error(
		`media: ${playerEngine} player over ${playerEngine === "chromium" ? "automatic transport selection" : "WebSocket fallback"} measured; all checks passed (${native ? "native publisher" : `${publisherEngine} publisher, ${capturePath(observed.get(publisherEngine)?.found ?? {})} capture`})`,
	);
}

await finishTraces(code !== 0);
for (const browser of browsers) await browser.close().catch(() => {});
server.stop();
process.exit(code);
