import type { Effect } from "@moq/signals";
import type MoqPublish from "../../element.ts";
import { Camera, type End, Microphone, type State } from "../../source/index.ts";

type Variant = "live" | "audio-only" | "video-only" | "warning" | "connecting" | "error";

/** Status displayed by the badge. @internal */
export function deriveStatus(
	url: URL | undefined,
	status: "connecting" | "connected" | "disconnected",
	hasAudio: boolean,
	hasVideo: boolean,
	videoEnd: End["reason"] | undefined,
	audioEnd: End["reason"] | undefined,
): { variant: Variant; text: string } {
	if (videoEnd || audioEnd) {
		const input = videoEnd && audioEnd ? "Camera and microphone" : videoEnd ? "Camera" : "Microphone";
		const denied = [videoEnd, audioEnd].filter(Boolean).every((reason) => reason === "dismissed");
		return { variant: "error", text: `${input} ${denied ? "denied" : "failed"}` };
	}
	if (!url) return { variant: "error", text: "No URL" };
	if (status === "disconnected") return { variant: "error", text: "Disconnected" };
	if (status === "connecting") return { variant: "connecting", text: "Connecting" };
	if (!hasAudio && !hasVideo) return { variant: "warning", text: "No source" };
	if (!hasAudio && hasVideo) return { variant: "video-only", text: "Video only" };
	if (hasAudio && !hasVideo) return { variant: "audio-only", text: "Audio only" };
	return { variant: "live", text: "Live" };
}

// Why a device gave up, or undefined while it hasn't.
function reason(state: State): End["reason"] | undefined {
	return state.kind === "ended" ? state.reason : undefined;
}

/** Publishing status pill: Live / Audio only / Video only / Connecting / etc. */
export function statusBadge(parent: Effect, publish: MoqPublish): HTMLElement {
	const wrapper = document.createElement("div");
	wrapper.className = "badge";

	const dot = document.createElement("span");
	dot.className = "badge-dot";
	const text = document.createElement("span");
	text.className = "badge-text";
	wrapper.append(dot, text);

	parent.run((effect) => {
		const connection = effect.get(publish.activeConnection);
		const url = effect.get(connection.url);
		const status = effect.get(connection.status);
		const audioCapture = effect.get(publish.audio.in.capture);
		const audioSource = audioCapture ? effect.get(audioCapture.in.source) : undefined;
		const videoCapture = effect.get(publish.video.in.capture);
		const videoSource = videoCapture ? effect.get(videoCapture.in.source) : undefined;
		const muted = effect.get(publish.controls.audio.muted);
		const hidden = effect.get(publish.controls.video.visible) === "never";
		const video = effect.get(publish.sources.video);
		const audio = effect.get(publish.sources.audio);
		const videoEnd = video instanceof Camera ? reason(effect.get(video.out.state)) : undefined;
		const audioEnd = audio instanceof Microphone ? reason(effect.get(audio.out.state)) : undefined;

		const { variant, text: label } = deriveStatus(
			url,
			status,
			!!audioSource && !muted,
			!!videoSource && !hidden,
			videoEnd,
			audioEnd,
		);
		wrapper.dataset.variant = variant;
		text.textContent = label.toUpperCase();
	});

	return wrapper;
}
