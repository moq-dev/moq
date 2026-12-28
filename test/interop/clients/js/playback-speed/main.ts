/** DVR playback of a finished recording at several speeds, through real codecs. @module */
import "@moq/watch/element";
import "@moq/watch/ui";
import { Duration, now, sleep } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy } from "@moq/hang/container";
import * as Moq from "@moq/net";
import { Player } from "@moq/watch";

const WIDTH = 160;
const HEIGHT = 96;
const FRAME = 100_000;
const GROUP = 1_000_000;
const PACKET = 20_000;
const RATE = 48_000;

/** How a recording is published and played. */
export type Options = {
	/** How long the recording runs, in seconds. */
	seconds: number;
	/** Publish a still for each second. */
	stills: boolean;
};

/** What playback did over one measured stretch at one speed. */
export type Sample = {
	/** The speed in effect. */
	speed: number;
	/** Media seconds the playhead moved per second. */
	rate: number;
	/** New pictures shown per second. */
	pictures: number;
	/** Whether the last picture was a still from the thumbnail track. */
	still: boolean;
	/** How far the last picture sat from the playhead, in media seconds. */
	off: number;
	/** Whether audio played. */
	audible: boolean;
	/** What the player said it was doing at the end. */
	state: string;
};

declare global {
	interface Window {
		playSpeeds(options: Options, speeds: number[]): Promise<Sample[]>;
	}
}

type Chunk = { at: number; key: boolean; data: Uint8Array };

const copy = (chunk: EncodedVideoChunk | EncodedAudioChunk): Chunk => {
	const data = new Uint8Array(chunk.byteLength);
	chunk.copyTo(data);
	return { at: chunk.timestamp, key: chunk.type === "key", data };
};

function draw(context: OffscreenCanvasRenderingContext2D, at: number): void {
	context.fillStyle = `hsl(${(at / GROUP) * 40} 80% 50%)`;
	context.fillRect(0, 0, WIDTH, HEIGHT);
	context.fillStyle = "white";
	context.fillText((at / GROUP).toFixed(1), 8, 24);
}

async function encode(seconds: number, stills: boolean) {
	const canvas = new OffscreenCanvas(WIDTH, HEIGHT);
	const context = canvas.getContext("2d");
	if (!context) throw new Error("no 2d context");
	const failed = (error: DOMException) => reportError(error);

	const video: Chunk[] = [];
	const pictures = new VideoEncoder({ output: (chunk) => video.push(copy(chunk)), error: failed });
	pictures.configure({ codec: "vp8", width: WIDTH, height: HEIGHT, bitrate: 200_000 });
	const still: Chunk[] = [];
	for (let at = 0; at < seconds * GROUP; at += FRAME) {
		draw(context, at);
		const frame = new VideoFrame(canvas, { timestamp: at, duration: FRAME });
		pictures.encode(frame, { keyFrame: at % GROUP === 0 });
		frame.close();
		if (!stills || at % GROUP !== 0) continue;
		const image = await canvas.convertToBlob({ type: "image/jpeg" });
		still.push({ at, key: true, data: new Uint8Array(await image.arrayBuffer()) });
	}
	await pictures.flush();
	pictures.close();

	const audio: Chunk[] = [];
	const sound = new AudioEncoder({ output: (chunk) => audio.push(copy(chunk)), error: failed });
	sound.configure({ codec: "opus", sampleRate: RATE, numberOfChannels: 1, bitrate: 32_000 });
	const samples = (RATE * PACKET) / GROUP;
	for (let at = 0; at < seconds * GROUP; at += PACKET) {
		const data = new Float32Array(samples).map((_, i) => Math.sin(2 * Math.PI * 440 * (at / GROUP + i / RATE)) / 4);
		const block = new AudioData({
			format: "f32",
			sampleRate: RATE,
			numberOfFrames: samples,
			numberOfChannels: 1,
			timestamp: at,
			data,
		});
		sound.encode(block);
		block.close();
	}
	await sound.flush();
	sound.close();
	return { video, audio, still };
}

window.playSpeeds = async ({ seconds, stills }, speeds) => {
	const { video, audio, still } = await encode(seconds, stills);
	const origin = new Moq.Origin.Producer();
	const name = Moq.Path.from("recording");
	const { broadcast } = origin.route(name);
	const publish = (track: string, chunks: Chunk[], wrap: (chunk: Chunk) => Uint8Array) => {
		const producer = broadcast.createTrack(track, { timescale: Moq.Time.Timescale.MICRO, maxAge: null });
		if (!producer) throw new Error("the track already exists");
		let group: Moq.Group.Producer | undefined;
		let start = -1;
		for (const chunk of chunks) {
			const frame = { payload: wrap(chunk), timestamp: Moq.Time.Timestamp.fromMicros(chunk.at) };
			const next = Math.floor(chunk.at / GROUP);
			if (group && next === start) group.writeFrame(frame);
			else {
				group?.finishAt(BigInt(next * GROUP));
				group = producer.appendGroup(frame);
				start = next;
			}
		}
		group?.finishAt(BigInt(seconds * GROUP));
		producer.finish();
	};
	const legacy = ({ at, data }: Chunk) => Legacy.encodeFrame(data, Duration.micros(at));
	publish("video", video, legacy);
	publish("audio", audio, legacy);
	if (stills) publish("still", still, ({ data }) => data);

	const canvas = document.createElement("canvas");
	document.body.append(canvas);
	const player = new Player({
		origin,
		name,
		mode: "dvr",
		catalogFormat: "manual",
		catalog: {
			video: {
				renditions: {
					video: Catalog.VideoConfigSchema.parse({
						codec: "vp8",
						container: { kind: "legacy" },
						codedWidth: WIDTH,
						codedHeight: HEIGHT,
					}),
				},
			},
			audio: {
				renditions: {
					audio: Catalog.AudioConfigSchema.parse({
						codec: "opus",
						container: { kind: "legacy" },
						sampleRate: RATE,
						numberOfChannels: 1,
					}),
				},
			},
			...(stills && {
				thumbnail: {
					renditions: {
						still: { mime: "image/jpeg", width: Catalog.u53(WIDTH), height: Catalog.u53(HEIGHT) },
					},
				},
			}),
		},
		video: { canvas, visible: "always" },
	});
	try {
		const { sync } = player;
		while (!sync.anchored.peek()) await sync.anchored.changed();
		const result: Sample[] = [];
		for (const speed of speeds) {
			player.controls.speed.set(speed);
			await sleep(Duration.millis(700));
			let pictures = 0;
			let heard = 0;
			const disposes = [
				player.video.out.timestamp.subscribe(() => pictures++),
				player.audio.out.timestamp.subscribe(() => heard++),
			];
			const [from, began] = [sync.now(), now()];
			await sleep(Duration.millis(1500));
			const [to, elapsed] = [sync.now(), now().since(began).asSecs()];
			for (const dispose of disposes) dispose();
			if (!from || !to) throw new Error("no playhead");
			const shown = player.video.out.timestamp.peek();
			if (!shown) throw new Error("no picture");
			result.push({
				speed: sync.speed.peek(),
				rate: to.saturatingSub(from).asSecs() / elapsed,
				pictures: pictures / elapsed,
				still: player.video.still.peek(),
				off: Math.abs(to.asSecs() - shown.asSecs()),
				audible: heard > 0,
				state: player.out.state.peek().kind,
			});
		}
		return result;
	} finally {
		player.close();
		origin.close();
		canvas.remove();
	}
};
