/**
 * The metric contract: what the page samples, what a row reduces to, and what a budget grades.
 *
 * This file is the schema, not a description of one. The page emits {@link Sample}s, `analyze.ts`
 * reduces them to a {@link Summary}, and `grade.ts` reads that against `budgets.json`. {@link METRICS}
 * says for every graded number what it counts, which clock it sits on, and how a series became one
 * value. `moq play --metrics` writes the same {@link Sample}s natively inside the shared metrics
 * envelope, and any other lane that emits the same {@link Summary} is comparable to this one by
 * construction.
 *
 * Conventions, stated once for everything below:
 *
 * - Every duration is milliseconds as a float. A sample count is converted at the rate it was
 *   counted at before it reaches a {@link Summary}.
 * - Every count is a non-negative integer. Every share is a fraction of 1.
 * - Every timestamp sits on a named {@link Clock} and is reduced to `viewer` before any two are
 *   subtracted. {@link Drift} records what each reduction took.
 *
 * @module
 */

/** Milliseconds, as a float. The unit of every duration in this schema. */
export type Ms = number;

/**
 * The clocks a timestamp can be taken on.
 *
 * - `viewer`: the page's `performance.now()`, monotonic. The reference every other clock is reduced
 *   to, so a stage span is always a difference of two `viewer` values.
 * - `render`: the page's `AudioContext` frame clock, the audio device's oscillator. Same host, so it
 *   is reduced by an offset and a drift fitted over the run from paired readings (see
 *   {@link MAX_RENDER_DRIFT}).
 * - `media`: the publisher's presentation timestamps, seen through the stream. Not a clock the viewer
 *   can read directly: its rate against `viewer` is fitted, its offset is unknowable from here.
 * - `publisher`, `relay`: other processes, often other machines. A timestamp taken there is reduced
 *   to `viewer` by an offset measured over the same session, NTP style: the offset at the midpoint of
 *   a round trip, with half the round trip as its uncertainty. A stage whose uncertainty exceeds
 *   the identity tolerance (see {@link STAGES}) is reported unmeasured rather than guessed. The
 *   browser lane carries no such timestamp yet, so every stage that needs one is null here.
 */
export type Clock = "viewer" | "render" | "media" | "publisher" | "relay";

/**
 * How a series became the one number a budget grades.
 *
 * - `total`: summed over the graded window.
 * - `per_min`: `total` divided by the graded window's length in minutes.
 * - `p50`, `p95`: nearest-rank percentile of the window's samples.
 * - `max`: the largest value in the window.
 * - `share`: the fraction of the window for which the condition held.
 * - `last`: the value at the end of the window.
 */
export type Aggregation = "total" | "per_min" | "p50" | "p95" | "max" | "share" | "last";

/** What one metric is: enough to read a number off a summary without guessing. */
export type MetricSpec = {
	/** What the raw measurement is counted in, before aggregation. */
	unit: "ms" | "count" | "share" | "dBTP";
	/** The clock its timestamps were taken on, before reduction to `viewer`. */
	clock: Clock;
	/** The aggregations reported for it, and therefore the budget keys that can grade it. */
	aggregations: Aggregation[];
	/** One plain line saying what it measures. */
	description: string;
};

/**
 * Every graded metric, keyed by its base name.
 *
 * A budget key is `<name>_<aggregation>`: `underruns` graded per minute is `underruns_per_min`. Naming
 * the aggregation in the key is what keeps "underruns: 3" and "underruns: 3/min" from being graded
 * against each other.
 */
export const METRICS = {
	underruns: {
		unit: "count",
		clock: "render",
		aggregations: ["total", "per_min"],
		description:
			"Render quanta the ring could only partly fill, or not fill at all, while it was playing. A quantum rendered while the ring is stalled is not one.",
	},
	short_quanta: {
		unit: "count",
		clock: "render",
		aggregations: ["total", "per_min"],
		description: "Of the underruns, the quanta the ring filled the front of and then ran dry part-way through.",
	},
	underrun_episodes: {
		unit: "count",
		clock: "render",
		aggregations: ["total", "per_min"],
		description: "Maximal runs of consecutive underruns: one audible gap each, however many quanta it spanned.",
	},
	underrun_ms: {
		unit: "ms",
		clock: "render",
		aggregations: ["total", "per_min", "max"],
		description:
			"Audio the ring failed to supply while playing: the missing samples at the device rate. `max` is the longest episode.",
	},
	player_underruns: {
		unit: "count",
		clock: "render",
		aggregations: ["total", "per_min"],
		description:
			"The player's own count, which its stats panel shows: each time the ring ran dry mid-playback and re-stalled to refill, plus each quantum it filled only part-way. `underruns` leaves out the run-dry ones, since the quanta after them render while stalled.",
	},
	player_skips: {
		unit: "count",
		clock: "render",
		aggregations: ["total", "per_min"],
		description:
			"The player's own count of skips: each jump that dropped buffered audio rather than playing it faster.",
	},
	trimmed_ms: {
		unit: "ms",
		clock: "media",
		aggregations: ["total", "per_min"],
		description:
			"The player's own count of media its skips dropped unplayed: the audio a listener lost. A time stretch's accelerate is not in it.",
	},
	accelerated_ms: {
		unit: "ms",
		clock: "media",
		aggregations: ["total", "per_min"],
		description: "The player's own count of media its time stretch removed by playing faster.",
	},
	clicks: {
		unit: "count",
		clock: "render",
		aggregations: ["total", "per_min"],
		description:
			"Waveform steps at the player's output (`src/clicks.ts`): a lone spike in the second difference, far above the residual either side of it. Budgeted on the replay rows.",
	},
	buzz_ms: {
		unit: "ms",
		clock: "render",
		aggregations: ["total"],
		description:
			"Output whose noise envelope repeats every render quantum (`src/clicks.ts`), such as comfort noise faded every 128 samples: a 375 Hz buzz at 48 kHz. Budgeted on the replay rows.",
	},
	clipped_samples: {
		unit: "count",
		clock: "render",
		aggregations: ["total"],
		description:
			"Samples at the player's output at or past full scale, over every channel (`src/peak.ts`), which a device flattens.",
	},
	true_peak_dbtp: {
		unit: "dBTP",
		clock: "render",
		aggregations: ["max"],
		description:
			"The highest level any channel of the player's output reaches between or on its samples, read at four times the rate (`src/peak.ts`). Past 0 a device clips though no sample does. Null when nothing sounded.",
	},
	stalled: {
		unit: "share",
		clock: "viewer",
		aggregations: ["share"],
		description:
			"Share of the window the ring spent stalled, refilling rather than playing: silence the player chose.",
	},
	silence: {
		unit: "share",
		clock: "render",
		aggregations: ["share"],
		description:
			"Share of rendered quanta under the silence floor at the player's output, whatever the cause. The published tone is never quiet, so any of it is a gap or a stall.",
	},
	av_lag_ms: {
		unit: "ms",
		clock: "media",
		aggregations: ["p50", "p95"],
		description:
			"How far the audio playhead trails the shared clock video plays from (`sync.now()`), sampled while playing: latency audio adds beyond the resolved target. Negative is audio ahead.",
	},
	recover_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["max"],
		description:
			"The longest stall or excursion until audio plays within one codec frame of its preceding 5 s median lag or within half a stretch hop (5 ms) of the shared clock.",
	},
	target_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["p50", "p95", "max"],
		description: "The playout delay the receiver resolved (`sync.out.delay`), sampled through the window.",
	},
	converge_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["last"],
		description:
			"From first audio to the last time the resolved target moved more than one bucket from its final value.",
	},
	render_load: {
		unit: "share",
		clock: "render",
		aggregations: ["max"],
		description:
			"Chromium's render capacity: the share of each quantum's budget the graph used. High says the runner, not the player, was short of time.",
	},
	video_freezes: {
		unit: "count",
		clock: "viewer",
		aggregations: ["total", "per_min"],
		description:
			"Video freezes: gaps between the pictures the player put up longer than two frame intervals, including one still open at the end.",
	},
	video_freeze_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["total", "max"],
		description: "How long the picture stood still in those freezes, summed, and the longest one as `max`.",
	},
	video_cadence_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["p95", "max"],
		description:
			"Inter-frame paint cadence deviation (`|dt - frame interval|`) for consecutive pictures in the window, catching micro-stutters shorter than a freeze and burst dumps.",
	},
	video_bursts: {
		unit: "count",
		clock: "viewer",
		aggregations: ["total", "per_min"],
		description:
			"Consecutive pictures painted less than half a frame interval apart, such as parked frames dumped after an unpaced delay drop.",
	},
	video_late: {
		unit: "count",
		clock: "viewer",
		aggregations: ["total", "per_min"],
		description:
			"The player's own count of video frames that arrived past their playout deadline across the window.",
	},
	video_skew_ms: {
		unit: "ms",
		clock: "media",
		aggregations: ["p50", "p95"],
		description:
			"Each picture's gap to audio as it went up: the audio playhead minus the picture's timestamp. Positive is video behind audio.",
	},
	video_recover_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["max"],
		description:
			"After each rise in the shaped rate, how long until video played two seconds without a freeze: from the rise to the start of that stretch, or to the next change if none began.",
	},
	video_downgrade_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["max"],
		description:
			"After each fall in the shaped rate that leaves no room for the rung playing plus audio, how long until the first picture of a rung that fits went up.",
	},
	video_upgrade_ms: {
		unit: "ms",
		clock: "viewer",
		aggregations: ["max"],
		description:
			"After each rise in the shaped rate that makes room for the top rung plus audio, how long until the top rung's first picture went up.",
	},
	video_switches: {
		unit: "count",
		clock: "viewer",
		aggregations: ["total"],
		description: "Changes of rung between consecutive pictures in the window.",
	},
	video_reversals: {
		unit: "count",
		clock: "viewer",
		aggregations: ["max"],
		description:
			"Oscillation: the most times within one rate step the rung turned back the way it came, counted from the rung playing as the rate changed. A clean step has none, however many rungs it walks.",
	},
} as const satisfies Record<string, MetricSpec>;

/** Every `<metric>_<aggregation>` key, in schema order, so tables read the same every run. */
export const METRIC_KEYS: string[] = Object.entries(METRICS).flatMap(([name, spec]) =>
	spec.aggregations.map((aggregation) => `${name}_${aggregation}`),
);

/** A quantum whose RMS at the player's output is under this is quiet. About -60 dBFS. */
export const SILENCE_RMS = 0.001;

/** Channels a browser recording keeps, interleaved: the player's output mixed to stereo. */
export const RECORD_CHANNELS = 2;

/** The listening lane's push-to-talk row: each press talks this long, in ms... */
export const PTT_TALK_MS = 3000;
/** ...and is released this long before the next. */
export const PTT_RELEASE_MS = 1500;

/** How a recording's `<tag>.f32` is laid out: interleaved float32, little endian. */
export type PcmLayout = {
	/** Frames per second. */
	rate: number;
	channels: number;
	/** The render frame its first frame played at, on the context's clock. Natively absent. */
	frame?: number;
};

/** How often the page samples. */
export const SAMPLE_INTERVAL_MS = 250;

/** A resolved target within this of its final value has settled. One estimator bucket. */
export const BUCKET_MS = 20;

/**
 * The render clock may run this far from the viewer's, as a fraction, before the row is void.
 *
 * Both oscillators are on one host, so real drift is parts per million. Past 1% the device is not
 * running at wall rate at all, which is a throttled or stalled context, and every render-clock count
 * would be read off a clock that was not moving.
 */
export const MAX_RENDER_DRIFT = 0.01;

/**
 * The stages an end-to-end delay splits into, in order, as exclusive spans.
 *
 * Exclusive is what makes the sum mean anything: each stage is defined by the two boundaries that
 * end the previous stage and start the next, so no two can claim the same millisecond.
 *
 * - `capture`: sound at the publisher's input to its samples being readable.
 * - `encode`: samples readable to the encoded frame existing.
 * - `publish_flush`: frame existing to it being written to the transport, where a publisher that
 *   batches frames holds them.
 * - `network`: written by the publisher to delivered to the viewer's container consumer, relay
 *   included.
 * - `jitter_buffer`: delivered to its decoded samples leaving the ring for a render quantum. The
 *   decoder runs inside this span in a live pipeline, so it is not also `decode`.
 * - `decode`: decode time that did not overlap the jitter buffer, which is zero while the ring holds
 *   anything.
 * - `render`: leaving the ring to leaving the audio graph.
 * - `device`: leaving the graph to the speaker (`outputLatency` plus `baseLatency`).
 * - `unaccounted`: end-to-end minus the sum of the rest. Named because a large one is the finding.
 *
 * The identity is `sum(stages) == end-to-end`, within the identity tolerance: 2 ms or 2% of the
 * total, whichever is larger.
 */
export const STAGES = [
	"capture",
	"encode",
	"publish_flush",
	"network",
	"jitter_buffer",
	"decode",
	"render",
	"device",
	"unaccounted",
] as const;

/** One of {@link STAGES}. */
export type Stage = (typeof STAGES)[number];

/** A stage span and where its number came from. */
export type StageSpan = {
	/** The span, or null when this lane cannot measure it. */
	ms: Ms | null;
	/** `measured` on the viewer clock, `declared` by the publisher, or `unmeasured`. */
	source: "measured" | "declared" | "unmeasured";
};

/** What reducing one clock to `viewer` took. */
export type Drift = {
	/** Which clock. */
	clock: Clock;
	/** Its rate against `viewer`, minus one: 0.001 runs 1 ms fast per second. Null when unmeasured. */
	rate: number | null;
	/** What was added to put it on the viewer epoch. Null when unmeasured or unknowable. */
	offset: Ms | null;
};

// ── the row ─────────────────────────────────────────────────────────────────

/** The audio codecs the matrix publishes. */
export type Codec = "opus" | "aac";

/**
 * Where a row played: a headless browser over the shaper, the shipped native player (`moq play`)
 * over the same shaper into a private PulseAudio null sink, or a {@link Trace} replayed through the
 * browser player's ring on a simulated clock, whose profile is the trace's name.
 */
export type Runtime = "chromium" | "native" | "replay";

/**
 * One matrix cell.
 *
 * A budget is keyed by the whole thing. The runtime, the codec, and its rate each move the expected
 * floor as much as the profile does, so a profile-only key would grade one cell against another's
 * threshold.
 */
export type Row = {
	runtime: Runtime;
	codec: Codec;
	/** Sample rate in Hz. */
	rate: number;
	profile: string;
};

/** The row as a flat string: a file name and a table label. */
export const rowKey = (row: Row): string => `${row.runtime}-${row.codec}-${row.rate}-${row.profile}`;

/** Parse {@link rowKey}. The profile is the only field that may contain a dash. */
export function parseRow(key: string): Row {
	const parts = key.split("-");
	const [runtime, codec, rate] = parts;
	const profile = parts.slice(3).join("-");
	const hz = Number.parseInt(rate ?? "", 10);
	if (
		(runtime !== "chromium" && runtime !== "native" && runtime !== "replay") ||
		(codec !== "opus" && codec !== "aac") ||
		!Number.isFinite(hz) ||
		profile === ""
	) {
		throw new Error(`not a row key: ${key}`);
	}
	return { runtime, codec, rate: hz, profile };
}

// ── what the recorder keeps ─────────────────────────────────────────────────

/**
 * One audio frame reaching the viewer's container consumer: when, on the `viewer` clock; its
 * timestamp, on the `media` clock; the group that carried it; and its encoded duration. A fifth
 * `true` marks the publisher's declared end at `timestamp` instead (the container's empty marker),
 * whose duration is zero: what follows it is declared silence, not an outage.
 */
export type Arrival =
	| [at: Ms, timestamp: Ms, group: number, duration: Ms]
	| [at: Ms, timestamp: Ms, group: number, duration: 0, end: true];

/** A recorded arrival trace, as checked in under `traces/`. The file name is its profile. */
export type Trace = {
	/** Bumped when a field's meaning changes. */
	version: 4;
	/** Where it was recorded: the relay, the broadcast, its publisher, the date. */
	source: string;
	/** The shape it carries, and why it is kept. */
	description: string;
	/** The transport the session negotiated. */
	transport: string;
	/** The smallest round trip the connection's PROBE reported, retained as a diagnostic. */
	rtt: Ms | null;
	/**
	 * The publisher's largest group as the subscription began, which a wire subscriber learns from the
	 * publisher's answer: the replay's consumer judges a group it skips unread as join backlog against it.
	 */
	largest: number;
	/** The audio rendition, as the catalog advertised it. */
	config: {
		codec: string;
		sampleRate: number;
		numberOfChannels: number;
		container: { kind: string };
		jitter?: number;
		delay?: number;
		[key: string]: unknown;
	};
	/** How long the recording observed, from the first arrival: silence after the last one is an outage. */
	duration: Ms;
	/** Every arrival in order, `at` counted from the first. */
	arrivals: Arrival[];
};

/** The codec a trace's rendition is, as a row names it. */
export function traceCodec(trace: Trace): Codec {
	const codec = trace.config.codec;
	if (codec === "opus") return "opus";
	if (codec.startsWith("mp4a")) return "aac";
	throw new Error(`no row codec for ${codec}`);
}

// ── what the page emits ─────────────────────────────────────────────────────

/** A run of consecutive quanta the ring did not fill, as the output tap saw it. */
export type Gap = {
	/** Where the first missing sample would have played, on the `render` clock. */
	at: Ms;
	/** The missing audio, at the device rate. */
	ms: Ms;
	/** Quanta in it the ring did not fill, short and silent alike. */
	quanta: number;
	/** Of those, the quanta it filled the front of. */
	short: number;
};

/** A change in whether the ring is stalled, stamped on the `render` clock when the page saw it. */
export type Stall = {
	at: Ms;
	stalled: boolean;
};

/** A video picture the canvas painted, as the page saw it. */
export type Frame = {
	/** When it went up, on the `viewer` clock. */
	at: Ms;
	/** Its timestamp, on the `media` clock. */
	timestamp: Ms;
	/** Its displayed height in pixels, which names its rung. */
	height: number;
	/** The audio playhead at that instant, on the `media` clock, or absent with none. */
	audio?: Ms;
};

/** A video rendition the catalog advertised: one rung of the ladder. */
export type Rung = {
	name: string;
	/** Its advertised bitrate, bits per second, or absent when the publisher declared none. */
	bitrate?: number;
	/** Its coded height in pixels. */
	height?: number;
	/** Its advertised frame rate, frames per second. */
	framerate?: number;
};

/** What the harness's own publisher encoded, as `ladder.json` holds it. Bitrates are bits per second. */
export type Encoded = {
	audio: number;
	video: { width: number; height: number; bitrate: number }[];
};

/** One shaped downlink rate, from `at` until the next, on the `viewer` clock. */
export type RateStep = {
	at: Ms;
	/** Bits per second. */
	bps: number;
};

/** Native only: audio resuming after a silence the publisher declared, such as a push-to-talk mute. */
export type Utterance = {
	/** When the player wrote it to the speaker, on the `viewer` clock. */
	at: Ms;
	/** Its first sample's publisher timestamp, on the `media` clock. */
	timestamp: Ms;
};

/** The versioned envelope shared by every `moq --metrics` NDJSON line. */
type MetricsSchema = {
	version: 1;
	command: "play" | "import" | "export";
	session: {
		startedMs: Ms;
		finishedMs?: Ms;
		status?: "ok" | "error" | "aborted";
	};
	/** The negotiated transport, when this process dialed a relay. */
	transport?: {
		kind: string;
		version?: string;
		peerImplementation?: string;
	};
	/** Command-specific media metadata, present on playback summaries. */
	media?: Record<string, unknown>;
};

/** A command-specific metrics payload carried by the shared envelope. */
type MetricsRecord<T> = {
	schema: MetricsSchema;
	type: string;
} & T;

/**
 * One probe sample: what the player could read at that instant, plus what the tap reported since.
 *
 * The browser probe writes these from the page; `moq play --metrics` writes them natively, from its
 * device callback, inside a {@link MetricsRecord} with the equivalents noted below and every field
 * it cannot read left out.
 */
export type Sample = {
	/** `performance.now()`: the `viewer` clock. Natively, the process's monotonic clock. */
	at: Ms;
	/**
	 * `AudioContext.currentTime`, read at the same instant: the `render` clock. Natively, the frames
	 * the output device pulled over its rate.
	 */
	render?: Ms;

	/**
	 * The playhead sounding at the speaker, on the `media` clock. Undefined while there is none. In
	 * the browser `audio.out.timestamp`, projected at the wall rate from when the player last reported
	 * it, and held while stalled. Natively, projected from the last write into the speaker at the wall
	 * rate, held at its end.
	 */
	timestamp?: Ms;
	/**
	 * `audio.out.stalled`: the ring is refilling rather than playing. The native ring never refills
	 * on its own (the player pads a dry ring with silence, which `silence` counts), so natively this
	 * is only a sink with nothing written yet, or none at all.
	 */
	stalled?: boolean;
	/** `sync.now()`: where the shared clock puts video, on the `media` clock. Natively, `sync::Consumer::position`. */
	clock?: Ms;
	/** `sync.out.delay`: the resolved playout target. Natively, the target the speaker is held on. */
	delay?: Ms;
	/**
	 * `audio.out.stats.underruns`, cumulative: the player's own count, which the stats panel shows.
	 * Unset natively.
	 */
	playerUnderruns?: number;
	/**
	 * `audio.out.stats.skips`, cumulative: the player's own count of jumps that dropped buffered audio
	 * rather than playing it faster. Natively, each trim of the ring, skip at the stretch's fast
	 * threshold, or write a full ring refused.
	 */
	playerSkips?: number;
	/** `audio.out.stats.trimmed`, cumulative: the media those skips dropped unplayed. */
	trimmed?: Ms;
	/** `audio.out.stats.accelerated`, cumulative: media the time stretch removed by playing faster. */
	accelerated?: Ms;
	/** The current connection PROBE round trip. */
	rtt?: Ms;
	/** The connection's receive estimate from PROBE, bits per second: what ABR divides. */
	estimate?: number;
	/** The video rendition the player selected, which may not have shown yet. */
	rendition?: string;
	/** The selected rendition's advertised jitter at this sample. */
	jitter?: Ms;
	/** The selected rendition's advertised delay at this sample. */
	renditionDelay?: Ms;

	/** `AudioContext.outputLatency`. Natively, how far ahead of the speaker the host took the last buffer. */
	outputLatency?: Ms;
	/** `AudioContext.baseLatency`. */
	baseLatency?: Ms;
	/** `AudioContext.renderCapacity` average load, Chromium only. */
	renderLoad?: number;

	/**
	 * The tap's cumulative quanta rendered since the first audible one. Natively, 128-frame quanta at
	 * the device rate, classified by what the ring supplied rather than read off the output.
	 */
	quanta?: number;
	/** The tap's cumulative quanta under {@link SILENCE_RMS}. */
	quiet?: number;
	/** The tap's cumulative clicks at the player's output. Unset natively. */
	clicks?: number;
	/** The tap's cumulative output inside buzzing blocks, in ms. Unset natively. */
	buzz?: Ms;
	/** The tap's cumulative samples at or past full scale, over every channel. Unset natively. */
	clipped?: number;
	/** The tap's true peak since the previous sample, as a linear amplitude: 1 is full scale. Unset natively. */
	truePeak?: number;
	/** Gaps the tap closed since the previous sample. */
	gaps?: Gap[];
	/** Stall changes since the previous sample. */
	stalls?: Stall[];
	/** Video pictures put up since the previous sample. */
	frames?: Frame[];
	/** `video.out.stats.late`, cumulative: video frames received past their playout deadline. */
	videoLate?: number;
	/** Native only: cumulative device time filled with comfort noise for a declared silence. */
	comfort?: Ms;
	/** Native only: utterances resumed since the previous sample. */
	utterances?: Utterance[];
};

/** Read native metrics while also accepting the browser probe's unwrapped samples. */
export function readSamples(text: string): Sample[] {
	return text
		.split("\n")
		.filter((line) => line.trim() !== "")
		.flatMap((line) => {
			const value = JSON.parse(line) as MetricsRecord<Sample> | Sample;
			if (typeof value === "object" && value !== null && "schema" in value && "type" in value) {
				if (value.type !== "sample") return [];
				const { schema: _schema, type: _type, ...sample } = value;
				return [sample as Sample];
			}
			return [value as Sample];
		});
}

/** What the page, or the native driver, reports once the session is up. */
export type Environment = {
	/** The transport the session negotiated. Anything but WebTransport never crossed the UDP shaper. */
	transport?: string;
	/** The audio rendition's codec string. */
	codec?: string;
	/** The audio rendition's sample rate, Hz. */
	rate?: number;
	/** The publisher's declared flush span: the `publish_flush` stage. */
	jitter?: Ms;
	/** The full audio configuration needed to replay a captured live row. */
	config?: Trace["config"];
	/** With `--capture`, the publisher's largest group as the observer's subscription began, which a replayed row needs. */
	largest?: number;
	/** The AudioContext's rate, Hz, which the render clock counts in. Natively, the output device's. */
	contextRate?: number;
	/** The audio rendition's advertised bitrate, bits per second. */
	bitrate?: number;
	/** The video ladder the catalog advertised, absent on an audio-only broadcast. */
	video?: Rung[];
	/** `performance.timeOrigin`: the Unix epoch, in ms, of the `viewer` clock's zero. */
	timeOrigin?: Ms;
};

// ── what a row reduces to ───────────────────────────────────────────────────

/** The shaper's counters for one direction, as its exit line prints them. */
export type ShaperCounters = {
	packets: number;
	lost: number;
	overflowed: number;
	throttled: number;
	delayed: number;
	reordered: number;
	/** Dropped at the shaper's own socket, so the host's loss and not the path's. Null where unreported. */
	socketDropped: number | null;
};

/** The shaper's run: its seed, how it exited, and what it did. */
export type Shaper = {
	seed: number | null;
	/** Its exit status. Nonzero means the profile never acted, or forwarding stopped. */
	status: number | null;
	up: ShaperCounters | null;
	down: ShaperCounters | null;
};

/** Why a row cannot be graded. A void row is reported, and fails an enforced run. */
export type Void = {
	/** The assertion that failed. */
	assertion: string;
	/** What was seen instead. */
	detail: string;
};

/** Everything one row produced: the graded numbers and what makes them trustworthy. */
export type Summary = {
	/** Bumped when a metric's meaning changes, not when one is added. */
	version: 2;
	row: Row;
	/** Graded window, after the warmup. */
	windowMs: Ms;
	/** Discarded after first audio, before grading. */
	warmupMs: Ms;
	environment: Environment | null;
	/** Empty means the row is gradeable. */
	voids: Void[];
	/** Every {@link METRIC_KEYS} entry. Null is unmeasured, never zero. */
	metrics: Record<string, number | null>;
	stages: Record<Stage, StageSpan>;
	/** The delay the stages sum to, or null when no clock spans the whole path. */
	endToEnd: Ms | null;
	drift: Drift[];
	shaper: Shaper | null;
	/** Console warnings and errors, truncated. */
	notes: string[];
};

/** One budget: the whole row it applies to, and a ceiling per graded key. */
export type Budget = Row & { [key: string]: number | string };

/** The checked-in budget file. */
export type Budgets = {
	/** How the ceilings were arrived at. */
	note: string;
	rows: Budget[];
};
