import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy, MAX_AGE } from "@moq/hang/container";
import { Snapshot } from "@moq/json";
import * as Msf from "@moq/msf";
import { Identity, type Origin, Path, Time } from "@moq/net";
import type { manual } from "../../net/src/mock.ts";
import { defined } from "./defined.test-util.ts";
import { type browser, PACKET, QUANTUM_MS, RATE } from "./playback.test-util.ts";

export const FRAME = 40;
export const GOP = 1000;
export const NAME = Path.from("recording.hang");
const HEIGHT = 1080;

/** How a {@link record}ed broadcast is published. */
export type RecordOptions = {
	/** Its path: {@link NAME} unless set. */
	name?: Path.Valid;
	/** How long its tracks keep superseded groups, or null for good. */
	maxAge?: Duration | null;
	/** The catalog's timeline section. */
	sync?: Catalog.Root["sync"];
	/** Name renditions by a stable ID that each session points at its own track. */
	stable?: boolean;
	/** How long an audio group runs, in ms: a second unless set. */
	audioGroup?: number;
	/** The audio rendition's catalog warmup, in ms. */
	warmup?: number;
	/** Publish a utf8 caption per second, reading `<session>:<second>`, within a presentation window if given. */
	captions?: boolean | { start?: number; end?: number };
	/** Code every other picture after a keyframe as a B-frame, fed after the one following it. */
	bframes?: boolean;
	/** The bytes of each picture, a few unless set. */
	size?: number;
};

// A recording whose catalog is timed like its media, with a video group per second. Each ingest
// session names its own tracks, and its catalog snapshot takes effect at its first media.
export function record(origin: Origin.Producer, options: RecordOptions = {}) {
	const route = origin.route(options.name ?? NAME, { identity: { id: Identity.parse("recording"), epoch: 0n } });
	const { broadcast } = route;
	const maxAge = options.maxAge === undefined ? MAX_AGE : options.maxAge;
	const timed = { timescale: Time.Timescale.MILLI, maxAge };
	const catalog = new Snapshot.Producer<Catalog.Root>({
		track: defined(broadcast.createTrack(Catalog.TRACK, timed)),
		deltas: false,
	});
	const msf = defined(broadcast.createTrack("catalog", timed));
	const media = (name: string) => defined(broadcast.createTrack(name, { timescale: Time.Timescale.MICRO, maxAge }));
	type Session = {
		tag: number;
		silent?: boolean;
		audio?: Legacy.Producer;
		video?: Legacy.Producer;
		text?: Legacy.Producer;
	};
	const sessions: Session[] = [];
	const tracks = () => sessions.flatMap(({ audio, video, text }) => [audio, video, text].filter((track) => !!track));
	// A rendition's catalog ID, and the track it names when the ID is stable.
	const name = (tag: number, kind: string) =>
		options.stable ? { id: kind, track: { track: `${tag}.${kind}` } } : { id: `${tag}.${kind}`, track: {} };
	const audioGroup = options.audioGroup ?? GOP;
	const coded = (tag: number, key: boolean) => {
		const picture = new Uint8Array(Math.max(3, options.size ?? 0));
		picture.set([HEIGHT / 10, tag, Number(key)]);
		return picture;
	};

	// Publish both catalogs for a session's media at `at` ms, its video disabled unless `enabled`.
	const publish = (tag: number, at: number, kinds: { video: boolean; audio: boolean }, enabled = true) => {
		const [hd, mic, cc] = [name(tag, "hd"), name(tag, "mic"), name(tag, "cc")];
		catalog.update(
			{
				sync: options.sync,
				video: kinds.video
					? {
							renditions: {
								[hd.id]: Catalog.VideoConfigSchema.parse({
									...hd.track,
									codec: "avc1.640028",
									container: { kind: "legacy" },
									codedHeight: HEIGHT,
									codedWidth: (HEIGHT * 16) / 9,
									framerate: 1000 / FRAME,
									enabled: enabled ? undefined : false,
								}),
							},
						}
					: undefined,
				audio: kinds.audio
					? {
							renditions: {
								[mic.id]: Catalog.AudioConfigSchema.parse({
									...mic.track,
									codec: "opus",
									container: { kind: "legacy" },
									sampleRate: RATE,
									numberOfChannels: 1,
									warmup: options.warmup,
								}),
							},
						}
					: undefined,
				text: options.captions
					? {
							renditions: {
								[cc.id]: Catalog.TextConfigSchema.parse({
									...cc.track,
									format: "utf8",
									container: { kind: "legacy" },
									...(options.captions === true ? {} : options.captions),
								}),
							},
						}
					: undefined,
			},
			Time.Timestamp.fromMillis(at),
		);
		const declared: Msf.Track[] = [];
		if (kinds.video)
			declared.push({
				name: `${tag}.hd`,
				packaging: "legacy",
				role: "video",
				codec: "avc1.640028",
				width: (HEIGHT * 16) / 9,
				height: HEIGHT,
			});
		if (kinds.audio)
			declared.push({
				name: `${tag}.mic`,
				packaging: "legacy",
				role: "audio",
				codec: "opus",
				samplerate: RATE,
				channelConfig: "1",
			});
		msf.appendGroup({
			payload: Msf.encode({ tracks: declared }),
			timestamp: Time.Timestamp.fromMillis(at),
		}).finish();
	};

	return {
		catalog,
		/**
		 * Start an ingest session at `at` ms with the media `kinds` it carries, finishing the previous one.
		 * A `silent` one lists audio it never publishes.
		 */
		session(
			tag: number,
			at: number,
			kinds: { video: boolean; audio: boolean; silent?: boolean } = { video: true, audio: true },
		) {
			const last = sessions.at(-1);
			last?.audio?.finish();
			last?.video?.finish();
			last?.text?.finish();
			sessions.push({
				tag,
				silent: kinds.silent,
				audio: kinds.audio ? new Legacy.Producer(media(`${tag}.mic`), new Legacy.Format("audio")) : undefined,
				video: kinds.video ? new Legacy.Producer(media(`${tag}.hd`), new Legacy.Format("video")) : undefined,
				text: options.captions ? new Legacy.Producer(media(`${tag}.cc`), new Legacy.Format("data")) : undefined,
			});
			publish(tag, at, kinds);
		},
		/** Leave the current session's video in the catalog, disabled, from `at` ms. */
		disable(at: number) {
			const { tag, audio, video } = defined(sessions.at(-1));
			publish(tag, at, { video: !!video, audio: !!audio }, false);
		},
		/** Publish a catalog naming no media at `at` ms. */
		blank(at: number) {
			catalog.update({}, Time.Timestamp.fromMillis(at));
			msf.appendGroup({ payload: Msf.encode({ tracks: [] }), timestamp: Time.Timestamp.fromMillis(at) }).finish();
		},
		/** Write audio packets, pictures, and captions from `from` to `to` ms on the current session. */
		write(from: number, to: number) {
			const { tag, audio, video, text, silent } = defined(sessions.at(-1));
			for (let pts = from; pts < to; pts += PACKET) {
				if (!silent) audio?.encode(new Uint8Array([0xf8]), Duration.millis(pts), pts % audioGroup === 0); // 20 ms Opus TOC
				if (pts % GOP === 0)
					text?.encode(new TextEncoder().encode(`${tag}:${pts / GOP}`), Duration.millis(pts), true);
				if (pts % FRAME !== 0) continue;
				const key = pts % GOP === 0;
				const picture = (at: number) => video?.encode(coded(tag, key), Duration.millis(at), key);
				// The B-frame at an odd picture follows the next one in decode order.
				if (!options.bframes || key) picture(pts);
				else if (((pts % GOP) / FRAME) % 2 === 0) {
					picture(pts);
					picture(pts - FRAME);
				}
			}
		},
		/** Declare a pause in the current session at `at` ms. */
		pause(at: number) {
			const { audio, video, text } = defined(sessions.at(-1));
			audio?.discontinuity(Duration.millis(at));
			video?.discontinuity(Duration.millis(at));
			text?.discontinuity(Duration.millis(at));
		},
		finish() {
			for (const track of tracks()) track.finish();
			catalog.finish();
			msf.finish();
		},
		close() {
			route.close();
			for (const track of tracks()) track.close();
			catalog.close();
			msf.close();
		},
	};
}

// Advance `duration` ms a quantum at a time, collecting each painted picture and audible quantum.
export async function watch(clock: ReturnType<typeof manual>, device: ReturnType<typeof browser>, duration: number) {
	const pictures: { at: number; timestamp: number; publisher: number }[] = [];
	const audible: number[] = [];
	let drawn = device.refresh();
	for (let i = 0; i * QUANTUM_MS < duration; i++) {
		const at = i * QUANTUM_MS;
		if (device.quantum()?.some((sample) => sample !== 0)) audible.push(at);
		// A display shows what was drawn by one refresh at the next, which the player leads by.
		const picture = drawn;
		drawn = device.refresh();
		if (picture && pictures.at(-1)?.timestamp !== picture.timestamp / 1000)
			pictures.push({ at, timestamp: picture.timestamp / 1000, publisher: picture.publisher });
		await clock.advance(Duration.millis(QUANTUM_MS));
	}
	return { pictures, audible };
}

// Every picture from `from` to `to` ms, each shown once, in order.
export const frames = (from: number, to: number) =>
	Array.from({ length: Math.ceil((to - from) / FRAME) }, (_, i) => from + i * FRAME);
