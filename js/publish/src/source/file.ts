import * as Browser from "@moq/browser";
import { now } from "@moq/clock";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import type { InputAudioTrack, InputVideoTrack, VideoSample } from "mediabunny";
import { hosted } from "../assets.ts";
import { asError } from "../error.ts";
import * as MediaClock from "../media-clock.ts";
import { decodedStream, pace } from "./pace.ts";
import { Timeline } from "./timeline.ts";
import { ended, type Media, OFF, Phase, type State } from "./types.ts";

/** Signals the file source reads. */
export type FileInput = {
	/** Whether to decode the file. Defaults to true. When false the decode stops and `out.state` turns `off`. */
	enabled: Getter<boolean>;
};

/** Constructor options: the wired inputs plus the file to decode. */
export interface FileProps extends Inputs<FileInput> {
	/** Seed the file; also live-editable via `file.file` and {@link File.prompt}. */
	file?: globalThis.File | Signal<globalThis.File | undefined>;
}

/** Signals the file source derives. */
export type FileOutput = {
	/** The decode's phase: `prompting` while the file is probed, `ended` with the error if it can't be decoded. */
	state: Getter<State>;
	/** The sources decoded from the file, otherwise undefined. */
	source: Getter<Media | undefined>;
	/**
	 * Why the file, or one of its tracks, can't be decoded. A track that fails while the other keeps
	 * playing is reported only here: `state` stays `live`. Clears with the next file or enable.
	 */
	error: Getter<Error | undefined>;
};

/** @internal Lazy demuxer import, replaceable in teardown tests. */
export const media = {
	load: () => import("mediabunny"),
};

// Image, video, and audio files we know how to decode (see #decode).
const ACCEPT = "image/*,video/*,audio/*";

// The rate the encoder and catalog plan a still image for. Its one frame never changes, so the
// capture repeats it at its 4 Hz floor instead.
const IMAGE_FRAME_RATE = 30;

// How many packets to measure when estimating the file's frame rate.
const FRAME_RATE_SAMPLES = 100;

/**
 * Decodes a local file into looping publish sources.
 *
 * The file is demuxed and decoded directly rather than played through a `<video>` element, so the
 * frames carry the container's own timestamps, audio works on every browser, and nothing stops when
 * the window isn't composited.
 */
export class File {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<FileInput>;

	/** The file to decode. Written by {@link prompt}, or set it directly. */
	readonly file: Signal<globalThis.File | undefined>;

	readonly #state = new Phase();
	readonly #out = {
		state: this.#state.state,
		source: this.#state.source,
		error: this.#state.error,
	};
	/** The derived outputs, read-only. */
	readonly out: Readonlys<FileOutput> = this.#out;

	#signals = new Effect();

	constructor(props?: FileProps) {
		this.in = {
			enabled: getter(props?.enabled ?? true),
		};
		this.file = Signal.from(props?.file);

		this.#signals.run((effect) => {
			const values = effect.getAll([this.file, this.in.enabled]);
			if (!values) return;
			const [file] = values;

			this.#state.set({ kind: "prompting" });
			effect.cleanup(() => this.#state.set(OFF));
			const signal = effect.abort;
			// The live tracks whose decode failed. One failing ends only itself; the file ends once all have.
			const failed = new Set<keyof Media>();
			const onError = (err: unknown, track?: keyof Media) => {
				if (signal.aborted) return;
				console.error("Failed to decode file:", err);
				const state = this.#state.state.peek();
				if (state.kind === "live" && track) {
					failed.add(track);
					const tracks = (["video", "audio"] as const).filter((kind) => state.media[kind]);
					if (!tracks.every((kind) => failed.has(kind))) {
						if (!this.#state.partial.peek()) this.#state.partial.set(asError(err));
						return;
					}
				}
				this.#state.set(ended(err));
			};
			const decode = file.type.startsWith("image/")
				? this.#decodeImage(file, effect, onError)
				: this.#decodeMedia(file, effect, onError);
			decode.catch(onError);
		});
	}

	/**
	 * Open a native file picker and use the chosen file as the source.
	 * Must be called from within a user gesture (e.g. a click handler), otherwise the browser blocks the dialog.
	 */
	prompt() {
		const input = document.createElement("input");
		input.type = "file";
		input.accept = ACCEPT;
		input.addEventListener("change", () => {
			const file = input.files?.[0];
			if (file) this.file.set(file);
		});
		input.click();
	}

	async #decodeImage(file: globalThis.File, effect: Effect, onError: (error: unknown, track?: keyof Media) => void) {
		const signal = effect.abort;

		const bitmap = await createImageBitmap(file);
		if (signal.aborted) {
			bitmap.close();
			return;
		}
		effect.cleanup(() => bitmap.close());

		// One frame, then nothing until teardown ends the stream.
		let sent = false;
		const frames = decodedStream<VideoFrame>(
			{
				async pull(controller) {
					if (sent && !signal.aborted) {
						await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }));
					}
					// The bitmap is closed on teardown, so stop before building a frame from a dead one.
					if (signal.aborted) {
						controller.close();
						return;
					}
					sent = true;
					const timestamp = Math.round(MediaClock.now().asMicros());
					controller.enqueue(new VideoFrame(bitmap, { timestamp }));
				},
			},
			(err) => onError(err, "video"),
		);

		this.#state.set({ kind: "live", media: { video: { frames, frameRate: IMAGE_FRAME_RATE } } });
	}

	async #decodeMedia(file: globalThis.File, effect: Effect, onError: (error: unknown, track?: keyof Media) => void) {
		const signal = effect.abort;
		// Keep the picker and image path available without downloading the media demuxers.
		const { ALL_FORMATS, AudioSampleSink, BlobSource, Input, VideoSampleSink } = await media.load();
		if (signal.aborted) return;

		const input = new Input({ source: new BlobSource(file), formats: ALL_FORMATS });
		effect.cleanup(() => input.dispose());

		if (!(await input.canRead())) {
			// Disposing the input mid-read is a teardown, not a broken file.
			if (signal.aborted) return;
			throw new Error(`Cannot publish "${file.name}": unrecognized container format.`);
		}

		const [video, audio] = await Promise.all([input.getPrimaryVideoTrack(), input.getPrimaryAudioTrack()]);

		// Install the WebCodecs polyfill before probing: canDecode() reports false when AudioDecoder
		// is missing rather than throwing, so probing first would drop the audio track on an engine
		// the polyfill could have covered. A no-op wherever WebCodecs is native.
		if (audio) await Browser.Libav.polyfill(hosted.url);

		// A codec this browser can't decode drops just its own track: the other one is usually still
		// publishable, and a video-only publish beats failing outright.
		const [videoOk, audioOk] = await Promise.all([decodable(video, file), decodable(audio, file)]);
		if (!videoOk && !audioOk) {
			if (signal.aborted) return;
			throw new Error(`Cannot publish "${file.name}": no decodable audio or video track.`);
		}

		// Pace from the first published sample rather than zero: an MPEG-TS PTS, for one, starts
		// wherever the recording did, and audio priming can start before zero. One origin for both
		// tracks keeps their offset.
		const published = [videoOk ? video : null, audioOk ? audio : null].filter((track) => track !== null);
		const [start, end] = await Promise.all([input.getFirstTimestamp(published), input.computeDuration(published)]);

		// The encoder sizes its bitrate off this, and a file's real cadence beats assuming 30fps.
		const frameRate =
			video && videoOk ? (await video.computePacketStats(FRAME_RATE_SAMPLES)).averagePacketRate : undefined;
		const toFrame = video && videoOk ? await converter(video) : undefined;
		const format =
			audio && audioOk
				? { sampleRate: await audio.getSampleRate(), channelCount: await audio.getNumberOfChannels() }
				: undefined;

		// Pin the clock last. Probing the file takes a moment, and anchoring before that would leave
		// the first samples already overdue, so playback would open with a catch-up burst.
		//
		// One timeline for both tracks, so they restart together and stay in sync across loops.
		const timeline = new Timeline(now(), { start, end });

		const source: Media = {
			video:
				video && toFrame
					? {
							frames: pace(new VideoSampleSink(video), timeline, toFrame, signal, (err) =>
								onError(err, "video"),
							),
							frameRate,
						}
					: undefined,
			audio:
				audio && format
					? {
							samples: pace(
								new AudioSampleSink(audio),
								timeline,
								(sample) => sample.toAudioData(),
								signal,
								(err) => onError(err, "audio"),
							),
							// A file is whatever the user picked, so it carries no kind and the encoder
							// leaves the Opus tuning to the browser.
							...format,
						}
					: undefined,
		};

		if (signal.aborted) return;
		this.#state.set({ kind: "live", media: source });
	}

	/** Stop decoding and release the file. */
	close() {
		this.#signals.close();
		this.#state.set(OFF);
	}
}

// Phone footage is usually stored sideways with rotation metadata, which toVideoFrame() ignores
// because a VideoFrame can't carry it. Drawing through a canvas is the only way to bake it in.
async function converter(track: InputVideoTrack): Promise<(sample: VideoSample) => VideoFrame> {
	if ((await track.getRotation()) === 0) return (sample) => sample.toVideoFrame();

	const canvas = new OffscreenCanvas(await track.getDisplayWidth(), await track.getDisplayHeight());

	const ctx = canvas.getContext("2d");
	if (!ctx) throw new Error("Failed to create 2D canvas context");

	return (sample) => {
		sample.draw(ctx, 0, 0, canvas.width, canvas.height);
		return new VideoFrame(canvas, { timestamp: sample.microsecondTimestamp });
	};
}

// Whether we can decode this track, warning (rather than throwing) when we can't so the file's other
// track still publishes.
async function decodable(track: InputVideoTrack | InputAudioTrack | null, file: globalThis.File): Promise<boolean> {
	if (!track) return false;
	if (await track.canDecode()) return true;

	console.warn(
		`Publishing "${file.name}" without its ${track.type} track: this browser can't decode ${await track.getCodec()}.`,
	);
	return false;
}
