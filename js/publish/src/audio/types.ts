/**
 * What the audio carries, driving the default Opus application/signal settings on the encoder,
 * each of which an explicit OpusConfig can still override. A source without one leaves both to
 * the browser, which suits an unknown source like file playback.
 * - "voice": speech (microphone). Opus application=voip + signal=voice, and nothing is sent once the
 *   talker has been silent for 200 ms: that pause is a declared end, as a mute's is.
 * - "music": music or mixed content (screen/tab capture). Opus application=audio + signal=music.
 */
export type Kind = "voice" | "music";

/**
 * Which codec is in use, ignoring its tuning knobs. Lives here rather than next to the codec
 * configs so the capture can read it without depending on the encoder.
 */
export type CodecMime = "opus" | "aac";

/**
 * Where audio comes from: a live capture track, or a stream of samples we decoded ourselves.
 * A bare track carries no kind. Prefer the `{ track, kind }` object form when the kind is known,
 * so the encoder can pick the right Opus settings.
 */
export type Source = StreamTrack | SourceConfig | SampleSource;

/** A capture track plus the kind of audio it carries. */
export interface SourceConfig {
	/** The track to capture. */
	track: StreamTrack;
	/** What kind of audio the track carries, driving the Opus defaults. Omit it when unknown. */
	kind?: Kind;
}

/**
 * A stream of samples from something that isn't a capture device, e.g. a demuxed file.
 *
 * Samples are delivered in presentation order and consumed by the encoder, which closes each one.
 * Stamp their timestamps with `MediaClock.now()` in microseconds, the clock capture uses, so audio
 * and video stay in sync.
 *
 * Pace delivery at playback speed, for example one 20 ms block every 20 ms. Split larger decoded
 * buffers before enqueueing. The live encoder can drop the tail of a burst and signal a gap if
 * more than 100 ms of audio arrives before the browser can deliver encoded output.
 */
export interface SampleSource {
	/** The samples to encode. Cancelled when the source is dropped. */
	samples: ReadableStream<AudioData>;

	/** The rate the samples were decoded at, in Hz. The encoder resamples if the codec can't carry it. */
	sampleRate: number;

	/** The channel count the samples were decoded at. */
	channelCount: number;

	/** What kind of audio these samples carry, driving the Opus defaults. Omit it when unknown. */
	kind?: Kind;
}

/** Whether this source is a stream of decoded samples rather than a live capture track. */
export function isSampleSource(source: Source): source is SampleSource {
	// Structural check rather than `instanceof MediaStreamTrack` so this stays correct across realms.
	return "samples" in source;
}

/** What kind of audio the source carries, if it says. A bare track says nothing. */
export function sourceKind(source: Source): Kind | undefined {
	return "track" in source || "samples" in source ? source.kind : undefined;
}

/** Resolve the bare-track shorthand to its full config form. */
export function normalizeSource(source: StreamTrack | SourceConfig): SourceConfig {
	// Structural check rather than `instanceof MediaStreamTrack` so this stays correct across realms.
	return "track" in source ? source : { track: source };
}

/** The `getUserMedia` constraints that apply to audio. */
export type Constraints = Omit<
	MediaTrackConstraints,
	"aspectRatio" | "backgroundBlur" | "displaySurface" | "facingMode" | "frameRate" | "height" | "width"
>;

/** Stronger typing for the MediaStreamTrack interface. */
export interface StreamTrack extends MediaStreamTrack {
	/** Always audio. */
	kind: "audio";
	/** A new track on the same source, with its own settings and lifetime. */
	clone(): StreamTrack;
	/** The settings the track currently runs with. */
	getSettings(): TrackSettings;
}

/**
 * MediaTrackSettings can represent both audio and video, which means a LOT of possibly undefined properties.
 * This is a fork of the MediaTrackSettings interface with properties required for audio or video.
 */
export interface TrackSettings {
	/** The capture device. */
	deviceId: string;
	/** The physical device the capture device belongs to. */
	groupId: string;

	// Seems to be available on all browsers.
	/** The sample rate in Hz. */
	sampleRate: number;

	// The rest is optional unfortunately.
	/** Whether automatic gain control is on. */
	autoGainControl?: boolean;
	/** The channel count; Safari omits it. */
	channelCount?: number;
	/** Whether echo cancellation is on. */
	echoCancellation?: boolean;
	/** Whether noise suppression is on. */
	noiseSuppression?: boolean;
	/** The bits per sample. */
	sampleSize?: number;
}
