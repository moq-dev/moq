/**
 * Plays one native A/V row: the shipped `moq play` through the shaper, audio and video both, into the
 * files `--output-video` and `--output-audio` pace on the player's own clock. No device or display.
 *
 *     bun native-av.ts --moq target/debug/moq --url https://127.0.0.1:4501 \
 *         --relay http://127.0.0.1:4500 --broadcast av-opus.hang --height 360 --duration 60 \
 *         --tag native-opus-48000-av-steady --out <run dir>
 *
 * A file holds one picture size, so the player cannot step down the ladder: `--height` pins the rung.
 * One the profile's collapsed link cannot carry beside the audio is what fills its queue.
 *
 * Leaves the same pair the browser driver does, `<tag>.ndjson` and `<tag>.page.json`, read back from
 * the media by `src/lipsync.ts`, with the player's own `<tag>.player.ndjson`, `<tag>.wav`, and
 * `player-<tag>.log`. The pictures are dropped once read: a minute of them is 500 MB. Exits nonzero
 * when playback fails.
 *
 * @module
 */
import { closeSync, existsSync, openSync, readFileSync, readSync, rmSync, statSync } from "node:fs";
import { join } from "node:path";
import { parseArgs } from "node:util";
import { sleep } from "../../../interop/clients/js/harness.ts";
import { FPS } from "../../../interop/clients/js/src/pattern.ts";
import { type Heard, type Manifest, type Picture, type Presented, pictured, samplesOf } from "./src/lipsync.ts";
import type { Environment, Void } from "./src/schema.ts";

const { values } = parseArgs({
	options: {
		moq: { type: "string" },
		url: { type: "string" },
		relay: { type: "string" },
		broadcast: { type: "string" },
		height: { type: "string" },
		delay: { type: "string", default: "auto" },
		duration: { type: "string", default: "60" },
		tag: { type: "string" },
		out: { type: "string" },
	},
});

const { moq, url, relay, broadcast, tag, out } = values;
const height = Number(values.height);
const durationMs = Number.parseFloat(values.duration) * 1000;
const valid = Number.isInteger(height) && Number.isFinite(durationMs) && durationMs > 0;
if (!moq || !url || !relay || !broadcast || !tag || !out || !valid) {
	console.error(
		"usage: native-av.ts --moq BIN --url U --relay R --broadcast B --height H --tag T --out DIR [--delay auto] [--duration S>0]",
	);
	process.exit(2);
}

/** How long the session and the first picture get, together: the browser driver's budget. */
const STARTUP_MS = 20_000;
/** How long the player gets to finish its files and exit after Ctrl-C. */
const SHUTDOWN_MS = 10_000;

const file = (extension: string) => join(out, `${tag}.${extension}`);
const logFile = join(out, `player-${tag}.log`);
const voids: Void[] = [];
const refuse = (assertion: string, detail: string) => {
	console.error(`void: ${assertion}: ${detail}`);
	voids.push({ assertion, detail });
};

/** The rendition `--height` lines tall, off the relay directly rather than through the shaper. */
async function rung(): Promise<string> {
	const command = [moq as string, "--connect", relay as string, "--broadcast", broadcast as string];
	const fetched = Bun.spawn([...command, "fetch", "catalog.json", "--wait"], { stderr: "pipe", timeout: STARTUP_MS });
	const [text, log] = await Promise.all([new Response(fetched.stdout).text(), new Response(fetched.stderr).text()]);
	if ((await fetched.exited) !== 0) throw new Error(`no catalog for ${broadcast}: ${log}`);
	type Catalog = { video?: { renditions: Record<string, { codedHeight?: number }> } };
	const renditions = Object.entries((JSON.parse(text) as Catalog).video?.renditions ?? {});
	const name = renditions.find(([, config]) => config.codedHeight === height)?.[0];
	if (!name) throw new Error(`${broadcast} has no ${height}-line rendition: ${text}`);
	return name;
}

/** The left channel of the player's 16-bit WAV, whose header it writes last. */
function sounded(manifest: Manifest): Heard {
	const audio = manifest.audio;
	if (!audio) throw new Error("the player played no audio");
	const wav = readFileSync(file("wav"));
	const data = wav.indexOf("data", 12, "latin1") + 8;
	const frame = audio.channels * 2;
	const pcm = new Float32Array(Math.floor((wav.length - data) / frame));
	for (let i = 0; i < pcm.length; i++) pcm[i] = wav.readInt16LE(data + i * frame) / 32_768;
	return { pcm, rate: audio.sample_rate, start: 0 };
}

/** What each picture in the Y4M file shows, by its painted counter. */
function shown(presented: Presented[], origin: number): Picture[] {
	const fd = openSync(file("y4m"), "r");
	try {
		const header = Buffer.alloc(256);
		readSync(fd, header, 0, header.length, 0);
		const start = header.indexOf("\n") + 1;
		const params = header.toString("latin1", 0, start);
		const width = Number(params.match(/ W(\d+) /)?.[1]);
		if (!width || !params.includes(` H${height} `)) throw new Error(`unexpected picture size: ${params}`);
		// Each picture is a "FRAME" line, then its luma and quarter-size chroma planes.
		const marker = "FRAME\n".length;
		const luma = new Uint8Array(width * height);
		const size = marker + luma.length * 1.5;
		let illegible = 0;
		const pictures = presented.flatMap(({ index, pts, wall }) => {
			readSync(fd, luma, 0, luma.length, start + index * size + marker);
			const media = pictured(luma, width, pts / 1000);
			if (media === undefined) illegible++;
			return media === undefined ? [] : [{ at: wall / 1000 - origin, media }];
		});
		if (illegible > 0) refuse("video", `${illegible} of ${presented.length} pictures are not the pattern`);
		return pictures;
	} finally {
		closeSync(fd);
	}
}

let environment: Environment = {};
let failed = false;
let player: Bun.Subprocess | undefined;
try {
	const hash = (await fetch(`${relay}/certificate.sha256`).then((r) => r.text())).trim();
	const name = await rung();
	const args = [moq, "--connect", url, "--connect-tls-fingerprint", hash, "--broadcast", broadcast, "play"];
	args.push("--video-name", name, "--output-video", file("y4m"), "--output-audio", file("wav"));
	args.push("--metrics", file("player.ndjson"));
	if (values.delay !== "auto") args.push("--delay", values.delay);
	console.log(`player: ${args.join(" ")}`);
	player = Bun.spawn(args, { stdout: "inherit", stderr: Bun.file(logFile), env: { ...process.env, NO_COLOR: "1" } });

	const deadline = Date.now() + STARTUP_MS;
	while (!existsSync(file("y4m")) || statSync(file("y4m")).size === 0) {
		if (player.exitCode !== null) throw new Error(`the player exited ${player.exitCode} before a picture`);
		if (Date.now() >= deadline) throw new Error(`no picture within ${STARTUP_MS / 1000}s`);
		await sleep(250);
	}
	const end = Date.now() + durationMs;
	while (Date.now() < end) {
		if (player.exitCode !== null) throw new Error(`the player exited ${player.exitCode} mid-row`);
		await sleep(Math.min(1000, end - Date.now()));
	}
	player.kill("SIGINT");
	const exited = await Promise.race([player.exited, sleep(SHUTDOWN_MS).then(() => undefined)]);
	if (exited === undefined) throw new Error(`the player ignored Ctrl-C for ${SHUTDOWN_MS / 1000}s`);
	if (exited !== 0) throw new Error(`the player exited ${exited} on Ctrl-C; see ${logFile}`);

	const lines = readFileSync(file("player.ndjson"), "utf8").trim().split("\n");
	const records = lines.map((line) => JSON.parse(line) as Presented | Manifest);
	const manifest = records.find((record) => record.type === "manifest");
	if (!manifest) throw new Error("the player left no manifest");
	if (manifest.transport !== "webtransport") {
		refuse("transport", `negotiated ${manifest.transport ?? "nothing"}, which never crosses the UDP shaper`);
	}
	const heard = sounded(manifest);
	const timeOrigin = (manifest.audio?.start ?? 0) / 1000;
	const presented = records.filter((record) => record.type === "frame");
	const samples = samplesOf(heard, shown(presented, timeOrigin), height);
	await Bun.write(file("ndjson"), samples.map((sample) => `${JSON.stringify(sample)}\n`).join(""));
	environment = {
		transport: manifest.transport,
		codec: manifest.audio?.codec,
		contextRate: heard.rate,
		video: [{ name, height, framerate: FPS }],
		timeOrigin,
	};
} catch (err) {
	failed = true;
	refuse("driver", err instanceof Error ? err.message : String(err));
} finally {
	if (player && player.exitCode === null) player.kill("SIGKILL");
	await player?.exited;
	rmSync(file("y4m"), { force: true });
}

const log = existsSync(logFile) ? readFileSync(logFile, "utf8") : "";
const notes = log
	.split("\n")
	.filter((line) => / (WARN|ERROR) /.test(line))
	.slice(0, 200)
	.map((line) => line.slice(0, 200));

await Bun.write(file("page.json"), JSON.stringify({ environment, notes, voids }, null, 1));
process.exit(failed ? 1 : 0);
