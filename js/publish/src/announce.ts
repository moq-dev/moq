import type { Effect, Getter, Signal } from "@moq/signals";
import type { AnnounceMode, SourceType } from "./element.ts";
import type { State } from "./source/types.ts";

// One captured track, as the announce gate sees it.
interface Track {
	enabled: Getter<boolean>;
	source: Getter<unknown>;
	// Whether the encoder's config resolved, or can't until something outside it changes.
	settled: Getter<boolean | undefined>;
}

export interface Props {
	mode: Getter<AnnounceMode>;
	// The selected source while the element is connected; it stays set across capture gaps.
	source: Getter<SourceType | File | undefined>;
	camera: Getter<State | undefined>;
	// Called when the camera failed before going live, to report it and deselect the source.
	onStartupError: (error: Error) => void;
	video: Track;
	audio: Track;
}

// Drive `<moq-publish>`'s announce from its `announce` mode.
//
// In `source` mode the first announce also waits until every enabled, captured track settles. The
// broadcast serves no catalog until it is announced, so its first snapshot lists every rendition: a
// one-shot consumer (export, HLS, a recording) can't reinitialize for a track that joins later. Once
// a camera or microphone broadcast is announced it stays announced while that source stays selected
// and connected, so a capture gap (a device swap, mute, or retry) only edits the catalog.
export function run(effect: Effect, announcing: Signal<boolean>, props: Props): void {
	// The source the current announcement was made for; switching to another source must earn its own.
	let latched: SourceType | File | undefined;

	effect.run((effect) => {
		const mode = effect.get(props.mode);
		const source = effect.get(props.source);
		const videoEnabled = effect.get(props.video.enabled);
		const audioEnabled = effect.get(props.audio.enabled);
		// A muted or hidden track keeps capturing but publishes nothing, so it counts as absent. A
		// microphone is special because its capture is also the source that earns the announcement.
		const video = videoEnabled && effect.get(props.video.source) !== undefined;
		const audioSource = effect.get(props.audio.source) !== undefined;
		const audio = (audioEnabled || source === "microphone") && audioSource;

		const error = startupError(source, latched, videoEnabled, () => effect.get(props.camera));
		if (error) props.onStartupError(error);

		const settled = (!video || !!effect.get(props.video.settled)) && (!audio || !!effect.get(props.audio.settled));

		const next = gate(mode, source, latched, { videoEnabled, audioEnabled, video, audio, settled });
		latched = next.latched;
		announcing.set(next.announced);
	});
}

/** Only abandon a camera before going live. Later failures allow hot-plug recovery. @internal */
export function startupError(
	source: SourceType | File | undefined,
	latched: SourceType | File | undefined,
	videoEnabled: boolean,
	camera: () => State | undefined,
): Error | undefined {
	if (source !== "camera" || !videoEnabled || latched === source) return;
	const state = camera();
	return state?.kind === "ended" && state.reason === "error" ? state.error : undefined;
}

/** Decide what to advertise and which source has earned its announcement. @internal */
export function gate(
	mode: AnnounceMode,
	source: SourceType | File | undefined,
	latched: SourceType | File | undefined,
	tracks: { videoEnabled: boolean; audioEnabled: boolean; video: boolean; audio: boolean; settled: boolean },
) {
	const { videoEnabled, audioEnabled, video, audio, settled } = tracks;
	const camera = source === "camera";
	const microphone = source === "microphone";
	// Wait for every enabled camera track so denied permission cannot advertise a partial broadcast.
	// A microphone's captured track remains part of the gate while muted, so a held microphone can
	// announce once its catalog rendition settles even though it sends no audio frames.
	const ready = camera ? (!videoEnabled || video) && (!audioEnabled || audio) : true;
	const live = (video || audio) && ready;
	const active = source !== undefined && (camera || microphone || live);

	const announced = mode === "source" && active && (latched === source || (live && settled));
	return { announced, latched: announced && (live || latched === source) ? source : undefined };
}
