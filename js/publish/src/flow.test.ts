import { expect, test } from "bun:test";
import { Instant } from "@moq/clock";
import { explore } from "../../common/bfs.ts";
import { gate, startupError } from "./announce.ts";
import type { SourceType } from "./element.ts";
import { failure, fresh, Retry } from "./source/retry.ts";
import { deriveStatus } from "./ui/components/status-badge.ts";

type Track = "off" | "asking" | "encoding" | "settled" | "denied" | "lost" | "failed";
type State = {
	source: SourceType | null;
	video: Track;
	audio: Track;
	muted: boolean;
	hidden: boolean;
	announced: boolean;
	net: "connecting" | "connected" | "disconnected";
};
const initial: State = {
	source: null,
	video: "off",
	audio: "off",
	muted: false,
	hidden: false,
	announced: false,
	net: "connecting",
};
const captured = (track: Track) => track === "encoding" || track === "settled";
const reason = (track: Track) => (track === "denied" ? "dismissed" : track === "failed" ? "error" : undefined);
const url = new URL("https://example.org");

function* changes(s: State): Generator<[string, Partial<State>]> {
	for (const source of ["camera", "screen", "file"] as const) {
		if (source !== s.source) yield [`choose ${source}`, { source, video: "asking", audio: "asking" }];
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
		if (track === "settled") yield [`restart encoder ${kind}`, { [kind]: "encoding" }];
		if (captured(track)) yield [`lost ${kind}`, { [kind]: s.source === "camera" ? "lost" : "off" }];
		if (s.source === "camera" && (track === "lost" || track === "denied" || track === "failed"))
			yield [`manual retry ${kind}`, { [kind]: "asking" }];
		if (track === "denied" || track === "failed") yield [`new device ${kind}`, { [kind]: "asking" }];
	}
	yield ["mute", { muted: !s.muted }];
	yield ["hide", { hidden: !s.hidden }];
	if (s.net === "connecting") {
		yield ["connect", { net: "connected" }];
		yield ["refused", { net: "disconnected" }];
	} else yield ["drop/redial", { net: "connecting" }];
}
test("source announcements survive camera gaps but never transfer to another source", () => {
	const error = new Error("camera retries exhausted");
	let liveBeforeSettled = false;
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
				const video = !n.hidden && captured(n.video);
				const audio = !n.muted && captured(n.audio);
				n.announced = gate("source", n.source ?? undefined, latched, {
					videoEnabled: !n.hidden,
					audioEnabled: !n.muted,
					video,
					audio,
					settled: (!video || n.video === "settled") && (!audio || n.audio === "settled"),
				}).announced;
				yield [action, n];
			}
		},
		check(s, prev) {
			const camera = s.source === "camera";
			const video = !s.hidden && captured(s.video);
			const audio = !s.muted && captured(s.audio);
			const badge = deriveStatus(
				url,
				s.net,
				audio,
				video,
				camera ? reason(s.video) : undefined,
				camera ? reason(s.audio) : undefined,
			);
			if (!s.source && s.announced) throw new Error("StopStopsPublishing");
			if (camera && !s.hidden && s.video === "failed" && !s.announced) throw new Error("FailedOnlyAfterLive");
			if (camera && s.video === "denied" && s.audio !== "failed" && !badge.text.includes("denied"))
				throw new Error("DenialIsShown");
			if (s.net !== "connected" && badge.variant === "live") throw new Error("disconnected publisher reads live");
			const retained = prev?.announced && prev.source === s.source;
			if (camera && retained && !s.announced) throw new Error("camera gap withdrew announcement");
			if (!camera && !video && !audio && s.announced) throw new Error("ended share still announced");
			if (!retained && s.source) {
				const ready = camera
					? (s.hidden || s.video === "settled") && (s.muted || s.audio === "settled")
					: (!video || s.video === "settled") && (!audio || s.audio === "settled");
				if (s.announced !== ((audio || video) && ready)) throw new Error("first snapshot gate");
			}
			// LiveMeansWatchable has one accepted exception while the encoders start.
			if (badge.variant === "live" && !s.announced) {
				if (s.video !== "encoding" && s.audio !== "encoding") throw new Error("LiveMeansWatchable");
				liveBeforeSettled = true;
			}
		},
	});
	expect(liveBeforeSettled).toBe(true);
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
