import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Legacy, MAX_AGE } from "@moq/hang/container";
import { Origin, Path, Time } from "@moq/net";
import { Signal } from "@moq/signals";
import { Player } from "@moq/watch";

// Real WebCodecs and rendering, with publication controlled independently of wall time.
async function poster(audio: boolean, buffered: boolean, initiallyPaused = false) {
	const origin = new Origin.Producer();
	const name = Path.from("poster");
	const producerRoute = origin.route(name, { hidden: true });
	const producer = producerRoute.broadcast;
	const track = producer.createTrack("video");
	if (!track) throw new Error("the track already exists");
	const audioTrack = audio ? producer.createTrack("audio", { maxAge: MAX_AGE }) : undefined;
	// Each track's one group, opened with its first frame. Scale-less, so every frame names key 0.
	type Group = ReturnType<typeof track.appendGroup>;
	let group: Group | undefined;
	let audioGroup: Group | undefined;
	const at = Time.Timestamp.unscaled(0n);
	const catalog: Catalog.Root = {
		video: {
			renditions: {
				video: Catalog.VideoConfigSchema.parse({
					codec: "vp8",
					codedWidth: 64,
					codedHeight: 32,
					container: { kind: "legacy" },
				}),
			},
		},
		...(audio && {
			audio: {
				renditions: {
					audio: Catalog.AudioConfigSchema.parse({
						codec: "opus",
						sampleRate: 48000,
						numberOfChannels: 1,
						container: { kind: "legacy" },
					}),
				},
			},
		}),
	};
	producerRoute.announce();
	const canvas = document.createElement("canvas");
	document.body.append(canvas);
	const enabled = new Signal(true);
	const paused = new Signal(initiallyPaused);
	const player = new Player({
		enabled,
		paused,
		origin,
		name,
		catalogFormat: "manual",
		catalog,
		video: { canvas, visible: "always", backend: "2d" },
		delay: Duration.millis(100),
		lookahead: Duration.millis(buffered ? 1000 : 0),
	});
	const chunks = new Map<number, Uint8Array>();
	const encoder = new VideoEncoder({
		output(chunk) {
			const data = new Uint8Array(chunk.byteLength);
			chunk.copyTo(data);
			chunks.set(chunk.timestamp, data);
		},
		error(error) {
			throw error;
		},
	});
	encoder.configure({ codec: "vp8", width: 64, height: 32, bitrate: 100_000, latencyMode: "realtime" });
	const picture = new OffscreenCanvas(64, 32);
	const ctx = picture.getContext("2d");
	if (!ctx) throw new Error("no encoder canvas context");
	for (const timestamp of [0, 40_000, 100_000, 140_000]) {
		ctx.fillStyle = timestamp === 0 ? "red" : "blue";
		ctx.fillRect(0, 0, 64, 32);
		const frame = new VideoFrame(picture, { timestamp });
		encoder.encode(frame, { keyFrame: true });
		frame.close();
	}
	await encoder.flush();
	encoder.close();
	const push = (timestamp: number) => {
		const payload = chunks.get(timestamp);
		if (!payload) throw new Error("missing encoded frame");
		const frame = { payload: Legacy.encodeFrame(payload, Duration.micros(timestamp)), timestamp: at };
		if (group) group.writeFrame(frame);
		else group = track.appendGroup(frame);
	};
	return {
		push,
		enabled: (value: boolean) => enabled.set(value),
		paused: (value: boolean) => paused.set(value),
		async audio() {
			if (!audioTrack) throw new Error("no audio track");
			const encode = new AudioEncoder({
				output(chunk) {
					const data = new Uint8Array(chunk.byteLength);
					chunk.copyTo(data);
					const frame = {
						payload: Legacy.encodeFrame(data, Duration.micros(chunk.timestamp)),
						timestamp: at,
					};
					if (audioGroup) audioGroup.writeFrame(frame);
					else audioGroup = audioTrack.appendGroup(frame);
				},
				error(error) {
					throw error;
				},
			});
			encode.configure({ codec: "opus", sampleRate: 48000, numberOfChannels: 1, bitrate: 64_000 });
			for (let i = 0; i < 12; i++) {
				const frame = new AudioData({
					format: "f32-planar",
					sampleRate: 48000,
					numberOfFrames: 960,
					numberOfChannels: 1,
					timestamp: i * 20_000,
					data: new Float32Array(960),
				});
				encode.encode(frame);
				frame.close();
			}
			await encode.flush();
			encode.close();
		},
		state() {
			const context = canvas.getContext("2d");
			if (!context) throw new Error("no renderer canvas context");
			const rgba = context.getImageData(32, 16, 1, 1).data;
			return {
				timestamp: player.renderer.painted.peek()?.timestamp,
				decoded: !!player.video.out.frame.peek(),
				downloading: player.video.in.enabled.peek(),
				playing: player.sync.playing.peek(),
				paused: player.in.paused.peek(),
				color: rgba[0] > 160 ? "red" : rgba[2] > 160 ? "blue" : "black",
				audioTimestamp: player.audio.out.timestamp.peek()?.asMillis(),
				audioState: player.audio.out.context.peek()?.state,
			};
		},
		close() {
			player.close();
			group?.finish();
			audioGroup?.finish();
			producer.close();
			origin.close();
			canvas.remove();
		},
	};
}

declare global {
	interface Window {
		poster: Awaited<ReturnType<typeof poster>>;
		startPoster(audio: boolean, buffered: boolean, initiallyPaused?: boolean): Promise<void>;
	}
}
window.startPoster = async (audio, buffered, initiallyPaused) => {
	window.poster = await poster(audio, buffered, initiallyPaused);
};
