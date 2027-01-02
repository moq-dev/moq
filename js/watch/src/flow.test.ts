import { expect, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import * as Catalog from "@moq/hang/catalog";
import { explore } from "../../common/bfs.ts";
import { afterDial } from "../../net/src/connection/goaway.ts";
import { SessionCode, SessionError } from "../../net/src/error.ts";
import { choose as audio } from "./audio/selection.ts";
import { audioStalled, hasTail, PlaybackHealth, status, videoBuffering, videoEnabled } from "./flow.ts";
import { playerState } from "./state.ts";
import { isWaiting } from "./ui/status.ts";
import { enabledRenditions, choose as video } from "./video/selection.ts";

type Media = "waiting" | "playing" | "stalled" | "ended";
type State = {
	net: "connecting" | "retrying" | "refused" | "connected" | "synced";
	source: "offline" | "live" | "finished";
	catalog: "absent" | "loading" | "live" | "unsupported" | "error";
	video: Media;
	audio: Media;
	paused: boolean;
	visible: boolean;
	muted: boolean;
};
const reset = { video: "waiting", audio: "waiting" } as const;
const initial: State = {
	net: "connecting",
	source: "offline",
	catalog: "absent",
	...reset,
	paused: false,
	visible: true,
	muted: false,
};
const relay = new Error("relay");
const broadcast = new Error("broadcast");
const url = new URL("https://example.org");

test("discovery, catalog updates and independently draining audio and video", () => {
	explore<State>({
		initial: [initial, { ...initial, source: "live" }],
		*next(s) {
			const synced = s.net === "synced";
			if (s.net === "connecting") {
				yield ["connect", { ...s, net: "connected" }];
				for (const [label, established, err] of [
					["first dial refused", false, relay],
					["first dial over capacity", false, new SessionError(SessionCode.TooManyRequests)],
					["redial fails", true, relay],
				] as const) {
					const action = afterDial(established, false, err);
					yield [label, { ...s, net: action === "stop" ? "refused" : "retrying" }];
				}
			}
			if (s.net === "retrying") yield ["redial", { ...s, net: "connecting" }];
			if (s.net === "connected")
				yield ["initial", { ...s, net: "synced", catalog: s.source === "offline" ? "absent" : "loading" }];
			if (synced || s.net === "connected") yield ["drop", { ...s, ...reset, net: "retrying", catalog: "absent" }];
			if (s.source !== "live")
				yield ["start", { ...s, ...reset, source: "live", catalog: synced ? "loading" : "absent" }];
			if (s.source !== "offline") yield ["stop/expire", { ...s, ...reset, source: "offline", catalog: "absent" }];
			if (s.source === "live")
				yield [
					"finish",
					{
						...s,
						source: "finished",
						video: s.video === "stalled" ? "playing" : s.video,
						audio: s.audio === "stalled" ? "playing" : s.audio,
					},
				];
			if (s.catalog === "loading" || s.catalog === "live") {
				yield ["catalog too new", { ...s, ...reset, catalog: "unsupported" }];
				yield ["broadcast refusal", { ...s, ...reset, catalog: "error" }];
				if (s.catalog === "loading") yield ["catalog arrives", { ...s, catalog: "live" }];
			}
			yield ["pause/play", { ...s, ...reset, paused: !s.paused }];
			yield ["visibility", { ...s, visible: !s.visible, video: "waiting" }];
			yield ["mute", { ...s, muted: !s.muted, audio: "waiting" }];
			if (s.catalog !== "live" || s.paused) return;
			for (const kind of ["audio", "video"] as const) {
				if (kind === "audio" ? s.muted : !s.visible) continue;
				if (s[kind] === "ended") continue;
				if (s[kind] !== "playing") yield [`frames ${kind}`, { ...s, [kind]: "playing" }];
				else if (s.source === "live") yield [`stall ${kind}`, { ...s, [kind]: "stalled" }];
				if (s.source === "finished") yield [`tail played ${kind}`, { ...s, [kind]: "ended" }];
			}
		},
		check(s, _, action) {
			if (action === "first dial refused" && s.net !== "refused")
				throw new Error("first failure must be explained");
			if (action === "redial fails" && s.net !== "retrying") throw new Error("redial gave up");
			const finished = s.source === "finished";
			const downloading = videoEnabled(true, s.visible, s.paused, s.video === "playing");
			if (!s.visible && downloading) throw new Error("invisible video");
			const tail = hasTail(downloading && s.video !== "ended", !s.muted && !s.paused && s.audio !== "ended");
			const state = status(s.catalog, s.net !== "synced", finished, tail);
			const net =
				s.net === "synced" || s.net === "connected"
					? "connected"
					: s.net === "connecting"
						? "connecting"
						: "disconnected";
			const timer = videoBuffering(
				downloading,
				s.video === "ended",
				s.video === "playing" || s.video === "stalled",
			);
			const videoDry = timer === "waiting" || (timer === "watching" && s.video === "stalled");
			const audioDry = audioStalled(s.audio !== "playing", () => s.audio === "ended");
			if ((s.video === "ended" && videoDry) || (s.audio === "ended" && audioDry))
				throw new Error("finished track buffering");
			const shown = playerState({
				enabled: true,
				paused: s.paused,
				live: true,
				connection: { url, status: net, error: s.net === "refused" ? relay : undefined, stopped: false },
				broadcast: {
					status: state,
					active: s.catalog !== "absent",
					error: state === "error" ? broadcast : undefined,
				},
				stalled: videoDry || (!s.muted && audioDry) ? {} : undefined,
				audioBlocked: false,
			});
			const spinning = isWaiting(shown);
			const offline = shown.kind === "offline";
			const refused = shown.kind === "failed" && shown.source === "connection";
			if (!s.paused && s.visible && s.video !== "playing" && s.video !== "ended" && shown.kind === "playing")
				throw new Error("NeverFrozenSilently");
			if (offline && (s.source === "live" || s.net !== "synced")) throw new Error("OfflineMeansOffline");
			if (s.net === "refused" && !refused) throw new Error("RefusalIsExplained");
			if (
				finished &&
				s.catalog === "live" &&
				!s.paused &&
				((s.visible && s.video !== "ended") || (!s.muted && s.audio !== "ended")) &&
				state !== "live"
			)
				throw new Error("tail truncated");
			if (
				finished &&
				(s.video === "stalled" ||
					s.audio === "stalled" ||
					(s.catalog === "live" && !tail && state !== "offline"))
			)
				throw new Error("FinishNeverStalls");
			if (state === "live" && !s.muted && !s.paused && s.audio === "stalled" && !spinning)
				throw new Error("silent audio underrun");
		},
	});
});

test("catalog replacement, explicit overrides and rate changes select only enabled tracks", () => {
	const container = { kind: "legacy" };
	const low = Catalog.VideoConfigSchema.parse({ codec: "vp8", container, bitrate: 100 });
	const high = Catalog.VideoConfigSchema.parse({ ...low, bitrate: 500 });
	const sound = Catalog.AudioConfigSchema.parse({ codec: "opus", container, sampleRate: 48000, numberOfChannels: 2 });
	explore({
		initial: [{ high: true, muted: false, pin: false, fast: false }],
		*next(s) {
			for (const k of Object.keys(s) as (keyof typeof s)[]) yield [k, { ...s, [k]: !s[k] }];
		},
		check(s) {
			const available = enabledRenditions({ low, high: { ...high, enabled: s.high } });
			expect(
				video(undefined, available, s.pin ? { name: "high" } : undefined, s.fast ? 1000 : 150, new Map()),
			).toBe(s.high && (s.fast || s.pin) ? "high" : "low");
			expect(
				audio(
					{ en: { ...sound, lang: "en" }, fr: { ...sound, lang: "fr", enabled: !s.muted } },
					{ name: s.pin ? "fr" : undefined },
					["en"],
				),
			).toBe(s.pin && !s.muted ? "fr" : "en");
		},
	});
});

test("PlaybackHealth(30) rejects multi-second stalls and clears observed cadence on reset", async () => {
	const clock = new Manual();
	const installed = clock.install();
	try {
		for (const stepMs of [2_500, 4_900]) {
			const health = new PlaybackHealth(30);
			expect(health.advance(0)).toBe(false);
			await clock.advance(Duration.millis(stepMs));
			expect(health.advance(stepMs * 1000)).toBe(false);
			await clock.advance(Duration.millis(stepMs));
			expect(health.advance(2 * stepMs * 1000)).toBe(false);
		}

		// A stall reset must clear #observed so the stalled step cannot widen the next cadence window.
		const health = new PlaybackHealth(30);
		expect(health.advance(0)).toBe(false);
		await clock.advance(Duration.millis(33));
		expect(health.advance(33_000)).toBe(false);
		// 3s stall triggers a reset at 3.033s.
		await clock.advance(Duration.millis(3_000));
		expect(health.advance(3_033_000)).toBe(false);
		// If #observed still held 3s, 2.5s steps after reset would appear valid and recover at 8.033s.
		await clock.advance(Duration.millis(2_500));
		expect(health.advance(5_533_000)).toBe(false);
		await clock.advance(Duration.millis(2_500));
		expect(health.advance(8_033_000)).toBe(false);

		// Undeclared ~1 fps video with slight timestamp jitter (1.001 s) still recovers after 5 s.
		const slow = new PlaybackHealth("auto");
		expect(slow.advance(0)).toBe(false);
		for (let i = 1; i <= 5; i++) {
			await clock.advance(Duration.millis(1_001));
			expect(slow.advance(i * 1_001_000)).toBe(i === 5);
		}
	} finally {
		installed.close();
	}
});
