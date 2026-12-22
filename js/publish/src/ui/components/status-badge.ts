import type { Effect, Getter } from "@moq/signals";
import type MoqPublish from "../../element.ts";
import { Camera, Microphone } from "../../source/index.ts";

type Variant = "live" | "audio-only" | "video-only" | "warning" | "connecting" | "error";

/** One track's progress from its device to the catalog. @internal */
export type Track =
	/** Muted, hidden, or without a source. */
	| "off"
	/** The browser refused the device. */
	| "denied"
	/** The device failed for good. */
	| "lost"
	/** The device is opening or reopening, such as behind a permission prompt. */
	| "opening"
	/** Captured, with no config in the catalog yet. */
	| "starting"
	/** Waiting for the page's first click or keypress. */
	| "gesture"
	/** The capture graph or the encoder failed. */
	| "failed"
	/** Listed in the catalog, so a viewer can play it. */
	| "ready";

/** What the badge summarizes. @internal */
export interface Status {
	url: URL | undefined;
	connection: "connecting" | "connected" | "disconnected";
	/** Whether the session's publish grant covers the broadcast name, or no grant limits it. */
	granted: boolean;
	announced: boolean;
	video: Track;
	audio: Track;
}

/** Status displayed by the badge: live only while a viewer could play every enabled track. @internal */
export function deriveStatus(status: Status): { variant: Variant; text: string } {
	const { video, audio } = status;
	// Name whichever inputs are in one of `states`, or undefined for neither.
	const which = (names: readonly [string, string], ...states: Track[]) =>
		names.filter((_, i) => states.includes(i === 0 ? video : audio)).join(" and ") || undefined;
	const devices = ["camera", "microphone"] as const;
	const media = ["video", "audio"] as const;

	const ended = which(devices, "denied", "lost");
	if (ended) {
		const lost = video === "lost" || audio === "lost";
		return { variant: "error", text: `${capitalize(ended)} ${lost ? "failed" : "denied"}` };
	}
	if (!status.url) return { variant: "error", text: "No URL" };
	if (status.connection === "disconnected") return { variant: "error", text: "Disconnected" };
	if (status.connection === "connecting") return { variant: "connecting", text: "Connecting" };
	if (video === "off" && audio === "off") return { variant: "warning", text: "No source" };
	if (!status.granted) return { variant: "error", text: "Name not allowed" };

	const failed = which(media, "failed");
	if (failed) return { variant: "error", text: `${capitalize(failed)} failed` };
	if (audio === "gesture") return { variant: "warning", text: "Click to enable audio" };
	const opening = which(devices, "opening");
	if (opening) return { variant: "connecting", text: `Waiting for ${opening}` };
	const starting = which(media, "starting");
	if (starting) return { variant: "connecting", text: `Starting ${starting}` };
	if (!status.announced) return { variant: "connecting", text: "Starting" };

	if (audio === "off") return { variant: "video-only", text: "Video only" };
	if (video === "off") return { variant: "audio-only", text: "Audio only" };
	return { variant: "live", text: "Live" };
}

function capitalize(text: string): string {
	return text.charAt(0).toUpperCase() + text.slice(1);
}

// How far a track has got.
function track(
	effect: Effect,
	props: {
		encoder: {
			failed: Getter<boolean | undefined>;
			out: { catalog: Getter<{ enabled?: boolean } | undefined> };
		};
		enabled: boolean;
		// The camera or microphone, which reports a refusal even while the track is off.
		device: Camera | Microphone | undefined;
		// The captured media.
		source: Getter<unknown> | undefined;
		blocked?: Getter<"gesture" | "failed" | undefined>;
	},
): Track {
	const { encoder, enabled, device, source, blocked } = props;
	const state = device && effect.get(device.out.state);
	if (state?.kind === "ended") return state.reason === "dismissed" ? "denied" : "lost";
	if (!enabled) return "off";
	if (!source || effect.get(source) === undefined) return device ? "opening" : "off";
	if (effect.get(encoder.failed)) return "failed";

	// A re-enabled track keeps its old config listed as disabled until it resolves a new one. Demand is no
	// part of this: an audio encoder without a subscriber is idle, not broken.
	const catalog = effect.get(encoder.out.catalog);
	if (catalog && catalog.enabled !== false) return "ready";

	// Only without a config: a replacement graph can fail while the one before it still captures.
	return (blocked && effect.get(blocked)) ?? "starting";
}

/** Publishing status pill: live, or what stands between the streamer and their viewers. */
export function statusBadge(parent: Effect, publish: MoqPublish): HTMLElement {
	const wrapper = document.createElement("div");
	wrapper.className = "badge";

	const dot = document.createElement("span");
	dot.className = "badge-dot";
	const text = document.createElement("span");
	text.className = "badge-text";
	wrapper.append(dot, text);

	parent.run((effect) => {
		const connection = effect.get(publish.out.connection);
		const url = effect.get(connection.url);
		const status = effect.get(connection.status);
		const name = effect.get(publish.broadcast.in.name);
		const auth = effect.get(connection.auth);
		const grant = auth && effect.get(auth.grant);

		const camera = effect.get(publish.sources.video);
		const video = track(effect, {
			encoder: publish.video,
			enabled: effect.get(publish.video.in.enabled),
			device: camera instanceof Camera ? camera : undefined,
			source: effect.get(publish.video.in.capture)?.in.source,
		});

		const microphone = effect.get(publish.sources.audio);
		const audioCapture = effect.get(publish.audio.in.capture);
		const audio = track(effect, {
			encoder: publish.audio,
			enabled: effect.get(publish.audio.in.enabled) && !effect.get(publish.audio.muted),
			device: microphone instanceof Microphone ? microphone : undefined,
			source: audioCapture?.in.source,
			blocked: audioCapture?.blocked,
		});

		const { variant, text: label } = deriveStatus({
			url,
			connection: status,
			// Versions without a grant, and a session still waiting for one, are not refused.
			granted: grant?.publish.matches(name) ?? true,
			announced: effect.get(publish.broadcast.in.announce),
			video,
			audio,
		});
		wrapper.dataset.variant = variant;
		text.textContent = label.toUpperCase();
	});

	return wrapper;
}
