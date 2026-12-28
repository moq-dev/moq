import { expect, test } from "bun:test";
import { Instant } from "@moq/clock";
import { explore } from "../../common/bfs.ts";
import { gate, startupError } from "./announce.ts";
import type { SourceType } from "./element.ts";
import { failure, fresh, Retry } from "./source/retry.ts";
import { type Track as Badge, deriveStatus } from "./ui/components/status-badge.ts";

// `broken` is captured media whose encoder failed, which settles the announce gate as `settled` does.
type Track = "off" | "asking" | "encoding" | "settled" | "broken" | "denied" | "lost" | "failed";
type State = {
	source: SourceType | null;
	video: Track;
	audio: Track;
	muted: boolean;
	hidden: boolean;
	announced: boolean;
	granted: boolean;
	net: "connecting" | "connected" | "disconnected";
};
const initial: State = {
	source: null,
	video: "off",
	audio: "off",
	muted: false,
	hidden: false,
	announced: false,
	granted: true,
	net: "connecting",
};
const captured = (track: Track) => track === "encoding" || track === "settled" || track === "broken";
const settled = (track: Track) => track === "settled" || track === "broken";
// What the badge reads for a track; device-backed tracks report their capture state.
function badged(track: Track, enabled: boolean, device: boolean): Badge {
	if (device && track === "denied") return "denied";
	if (device && track === "failed") return "lost";
	if (!enabled) return "off";
	if (track === "encoding") return "starting";
	if (track === "settled") return "ready";
	if (track === "broken") return "failed";
	return device ? "opening" : "off";
}
const url = new URL("https://example.org");

function* changes(s: State): Generator<[string, Partial<State>]> {
	for (const source of ["camera", "microphone", "screen", "file"] as const) {
		if (source !== s.source)
			yield [`choose ${source}`, { source, video: source === "microphone" ? "off" : "asking", audio: "asking" }];
	}
	if (s.source) yield ["stop", { source: null, video: "off", audio: "off" }];
	for (const kind of ["video", "audio"] as const) {
		const track = s[kind];
		if (track === "asking" || track === "lost") {
			yield [`grant/reopen ${kind}`, { [kind]: "encoding" }];
			yield [`deny ${kind}`, { [kind]: "denied" }];
			yield [`spent ${kind}`, { [kind]: "failed" }];
		}
		if (track === "encoding") yield [`settle ${kind}`, { [kind]: "settled" }];
		if (track === "encoding" || track === "settled") yield [`break encoder ${kind}`, { [kind]: "broken" }];
		if (settled(track)) yield [`restart encoder ${kind}`, { [kind]: "encoding" }];
		if (captured(track)) yield [`lost ${kind}`, { [kind]: s.source === "camera" ? "lost" : "off" }];
		if (s.source === "camera" && (track === "lost" || track === "denied" || track === "failed"))
			yield [`manual retry ${kind}`, { [kind]: "asking" }];
		if (track === "denied" || track === "failed") yield [`new device ${kind}`, { [kind]: "asking" }];
	}
	yield ["mute", { muted: !s.muted }];
	yield ["hide", { hidden: !s.hidden }];
	yield ["regrant", { granted: !s.granted }];
	if (s.net === "connecting") {
		yield ["connect", { net: "connected" }];
		yield ["refused", { net: "disconnected" }];
	} else yield ["drop/redial", { net: "connecting" }];
}
test("source announcements survive camera and microphone gaps but never transfer to another source", () => {
	const error = new Error("camera retries exhausted");
	explore<State>({
		initial: [initial],
		*next(s) {
			for (const [action, patch] of changes(s)) {
				const n = { ...s, ...patch };
				const latched = s.announced ? (s.source ?? undefined) : undefined;
				const failed = startupError(n.source ?? undefined, latched, !n.hidden, () =>
					n.video === "failed" ? { kind: "ended", reason: "error", error } : undefined,
				);
				if (failed) {
					n.source = null;
					n.video = n.audio = "off";
				}
				const video = n.source !== "microphone" && !n.hidden && captured(n.video);
				const audio = n.source === "microphone" ? captured(n.audio) : !n.muted && captured(n.audio);
				n.announced = gate("source", n.source ?? undefined, latched, {
					videoEnabled: !n.hidden,
					audioEnabled: !n.muted,
					video,
					audio,
					settled: (!video || settled(n.video)) && (!audio || settled(n.audio)),
				}).announced;
				yield [action, n];
			}
		},
		check(s, prev) {
			const camera = s.source === "camera";
			const video = s.source !== "microphone" && !s.hidden && captured(s.video);
			const audio = s.source === "microphone" ? captured(s.audio) : !s.muted && captured(s.audio);
			const badge = deriveStatus({
				url,
				connection: s.net,
				granted: s.granted,
				announced: s.announced,
				video: badged(s.video, !s.hidden, camera),
				audio: badged(s.audio, !s.muted, camera || s.source === "microphone"),
			});
			if (!s.source && s.announced) throw new Error("StopStopsPublishing");
			if (camera && !s.hidden && s.video === "failed" && !s.announced) throw new Error("FailedOnlyAfterLive");
			if (camera && s.video === "denied" && s.audio !== "failed" && !badge.text.includes("denied"))
				throw new Error("DenialIsShown");
			const retained = prev?.announced && prev.source === s.source;
			if (camera && retained && !s.announced) throw new Error("camera gap withdrew announcement");
			if (!camera && s.source !== "microphone" && !video && !audio && s.announced)
				throw new Error("ended share still announced");
			if (!retained && s.source) {
				const ready = camera
					? (s.hidden || settled(s.video)) && (s.muted || settled(s.audio))
					: (!video || settled(s.video)) && (!audio || settled(s.audio));
				if (s.announced !== ((audio || video) && ready)) throw new Error("first snapshot gate");
			}
			// Live exactly when a viewer can play every enabled track, and the other two name what is left.
			const reachable = s.net === "connected" && s.granted && s.announced;
			const denied = camera && [s.video, s.audio].some((track) => track === "denied" || track === "failed");
			const watchable = (track: Track, enabled: boolean) =>
				enabled && (camera || captured(track)) ? track === "settled" : undefined;
			const tracks = [watchable(s.video, !s.hidden), watchable(s.audio, !s.muted)];
			const healthy = reachable && !denied && tracks.includes(true) && !tracks.includes(false);
			const claims = ["live", "video-only", "audio-only"].includes(badge.variant);
			if (claims && !healthy) throw new Error("LiveMeansWatchable");
			if (healthy && !claims) throw new Error("WatchableMeansLive");
			if ((badge.variant === "live") !== (healthy && tracks[0] === true && tracks[1] === true))
				throw new Error("LiveMeansBothTracks");
		},
	});
});

test("transient camera losses spend a bounded budget until a device change", () => {
	const error = new Error("lost");
	explore<number>({
		initial: [0],
		*next(failures) {
			yield ["settings changed", 0];
			if (failures > Retry.LIMIT) return;
			let state = fresh();
			for (let i = 0; i <= failures; i++) state = failure(state, error, Instant.ZERO, 0.5);
			yield ["loss", state.kind === "spent" ? Retry.LIMIT + 1 : state.failures];
		},
		check(count, previous, action) {
			if (action === "loss") expect(count).toBe((previous ?? 0) + 1);
		},
	});
});
