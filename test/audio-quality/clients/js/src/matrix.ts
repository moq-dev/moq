/**
 * Which rows a run plays, and for how long: `run.sh`'s selection flags, checked and expanded.
 *
 * Imports only builtins, since `run.sh` lists its rows before the workspace is installed.
 *
 * @module
 */
import { readdirSync, readFileSync } from "node:fs";
import { basename } from "node:path";

const PROFILES = ["near-zero", "mild", "wide", "bursty", "step", "congestion", "fixed-250"];
// Audio beside a video ladder through an impaired downlink, shaped by the profiles under profiles/.
// Run on their own (`--av`): they play longer than the tone rows, and only the browser plays video.
const AV_PROFILES = ["av-bloat", "av-staircase", "av-wifi"];
// The listening lane: real clips (clips/README.md) through both players, recorded and exported.
const LISTEN_PROFILES = ["near-zero", "congestion", "evict", "drift-slow", "drift-fast", "bluetooth", "ptt"];
const CLIPS = ["speech", "music"];
const RUNTIMES = ["chromium", "native"];
// The rate is part of the row key: a 44.1 kHz stream's frames do not land on a 48 kHz quantum.
const RATES: Record<string, number> = { opus: 48000, aac: 44100 };
const CODECS = Object.keys(RATES);
// Every recorded trace is a profile too, replayed through the ring instead of played in a browser.
const TRACES = readdirSync(new URL("../../../traces/", import.meta.url))
	.filter((file) => file.endsWith(".json"))
	.map((file) => basename(file, ".json"))
	.sort();

/** What to play. An unset axis plays everything the lane has. */
export interface Selection {
	/** Named profiles, or one of the sets `--av` and `--replays` pick. */
	profiles?: string[] | "av" | "replays";
	runtimes?: string[];
	codecs?: string[];
	/** The clips a listening run plays. */
	clips?: string[];
	/** Whole seconds a row, as typed. */
	duration?: string;
	/** Record real speech and music instead of grading the tone. */
	listen?: boolean;
}

/** The rows a selection expands to. */
export interface Matrix {
	/** Seconds each live row plays. */
	duration: number;
	/** Live rows, `<runtime>-<codec>-<rate>-<profile>`; a listening row's clip stands where the codec does. */
	rows: string[];
	/** Recorded traces to replay. */
	traces: string[];
}

function valid(name: string, values: string[], known: string[]) {
	const unknown = values.find((value) => !known.includes(value));
	if (unknown !== undefined) throw new Error(`unknown ${name} '${unknown}' (known: ${known.join(" ")})`);
}

/** When a profile's path last changes, in whole seconds from shaper startup, rounded up. */
function lastChange(profile: string): number {
	if (["step", "congestion", "evict"].includes(profile)) return 30;
	if (!AV_PROFILES.includes(profile)) return 0;
	const file = new URL(`../../../profiles/${profile}.toml`, import.meta.url);
	const { up, down } = Bun.TOML.parse(readFileSync(file, "utf8")) as Record<
		"up" | "down",
		{ steps?: { at: string }[] } | undefined
	>;
	const changes = [...(up?.steps ?? []), ...(down?.steps ?? [])].map(({ at }) => {
		const [, value, unit] = /^([0-9.]+)(ms|s)$/.exec(at) ?? [];
		if (!unit) throw new Error(`${profile}: at = "${at}" is not in ms or s`);
		return Number(value) / (unit === "ms" ? 1000 : 1);
	});
	return Math.ceil(Math.max(0, ...changes));
}

/** Expand a selection into its rows, throwing on a name or duration no row can play. */
export function matrix(selection: Selection): Matrix {
	const { listen = false, runtimes = RUNTIMES, codecs = CODECS, clips = CLIPS } = selection;
	let profiles: string[];
	if (Array.isArray(selection.profiles)) profiles = selection.profiles;
	else if (listen) profiles = LISTEN_PROFILES;
	else if (selection.profiles === "av") profiles = AV_PROFILES;
	else if (selection.profiles === "replays") profiles = TRACES;
	else profiles = [...PROFILES, ...TRACES];

	if (listen) {
		valid("listening profile", profiles, LISTEN_PROFILES);
		valid("clip", clips, CLIPS);
	} else {
		valid("profile", profiles, [...PROFILES, ...AV_PROFILES, ...TRACES]);
	}
	valid("runtime", runtimes, RUNTIMES);
	valid("codec", codecs, CODECS);

	// Listening exports 30 s from the clip's first start past a 5 s warmup, so up to 17 s in, and
	// hears congestion's collapse at 25-26.5 s and its recovery. A minute otherwise, or 85 s with an
	// A/V profile: twenty seconds past the staircase's last change at 66 s.
	const fallback = listen ? "50" : profiles.some((profile) => AV_PROFILES.includes(profile)) ? "85" : "60";
	const typed = selection.duration ?? fallback;
	const duration = Number(typed);
	if (!/^[0-9]+$/.test(typed) || duration <= 5) {
		throw new Error(`--duration must be whole seconds, more than the 5s warmup (got '${typed}')`);
	}
	for (const profile of profiles) {
		const last = lastChange(profile);
		if (duration <= last) {
			throw new Error(`--duration must exceed ${profile}'s change, which ends by ${last}s`);
		}
	}

	const rows: string[] = [];
	const traces: string[] = [];
	for (const profile of profiles) {
		if (listen) {
			for (const clip of clips) {
				// Push-to-talk is speech, published from a browser microphone that ptt.ts opens whichever
				// players listen.
				if (profile === "ptt" && clip !== "speech") continue;
				for (const runtime of runtimes) {
					// Only the browser has a mute button to press.
					if (runtime === "native" && profile === "bluetooth") continue;
					rows.push(`${runtime}-${clip}-48000-${profile}`);
				}
			}
		} else if (TRACES.includes(profile)) {
			// Replays run the browser player's ring, so the native runtime has nothing to replay.
			if (runtimes.includes("chromium")) traces.push(profile);
		} else {
			for (const codec of codecs) {
				for (const runtime of runtimes) {
					// The native player plays no video, so it has no A/V row.
					if (runtime === "native" && AV_PROFILES.includes(profile)) continue;
					rows.push(`${runtime}-${codec}-${RATES[codec]}-${profile}`);
				}
			}
		}
	}
	return { duration, rows, traces };
}
