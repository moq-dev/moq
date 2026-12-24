/** An unmuted player over a live audio and video broadcast published in this page, with no relay. @module */
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import "@moq/watch/element";
import "@moq/watch/ui";
import { Signals } from "@moq/watch";

/** What the page logs of the player, as JSON after `report `. */
export type Report = {
	/** The AudioContext's state, once created. */
	context?: AudioContextState;
	/** Whether the audio ring reports a stall. */
	stalled: boolean;
	/** The media sounding, in milliseconds. */
	audio: number;
	/** The media on screen, in milliseconds. */
	video: number;
	/** Whether the buffering spinner shows. */
	spinner: boolean;
	/** The middle of the sound prompt, while it shows. */
	prompt?: { x: number; y: number };
};

const RATE = 48_000;
const FRAME = 960;
const FPS = 25;
const WIDTH = 640;
const HEIGHT = 360;

const origin = new Moq.Origin.Producer();
const { broadcast } = origin.route(Moq.Path.from("live"));
const publish = (name: "audio" | "video") => {
	const track = broadcast.createTrack(name, { timescale: Moq.Time.Timescale.MICRO });
	if (!track) throw new Error("the track already exists");
	const producer = new Container.Legacy.Producer(track, new Container.Legacy.Format(name));
	return (chunk: EncodedAudioChunk | EncodedVideoChunk) => {
		const data = new Uint8Array(chunk.byteLength);
		chunk.copyTo(data);
		producer.encode(data, Duration.micros(chunk.timestamp), chunk.type === "key");
	};
};
const error = (error: Error) => {
	throw error;
};

const canvas = new OffscreenCanvas(WIDTH, HEIGHT);
const context = canvas.getContext("2d");
if (!context) throw new Error("no canvas context");
const video = new VideoEncoder({ output: publish("video"), error });
video.configure({ codec: "vp8", width: WIDTH, height: HEIGHT, bitrate: 500_000, latencyMode: "realtime" });
const audio = new AudioEncoder({ output: publish("audio"), error });
audio.configure({ codec: "opus", sampleRate: RATE, numberOfChannels: 1 });

const start = performance.now();
let pictures = 0;
let samples = 0;
setInterval(() => {
	const elapsed = performance.now() - start;
	context.fillStyle = "#146";
	context.fillRect(0, 0, WIDTH, HEIGHT);
	context.fillStyle = "white";
	context.font = "90px sans-serif";
	context.fillText(`${pictures}`, 80, 220);
	const frame = new VideoFrame(canvas, { timestamp: Math.round(elapsed * 1000) });
	video.encode(frame, { keyFrame: pictures++ % FPS === 0 });
	frame.close();

	for (; samples < (elapsed / 1000) * RATE; samples += FRAME) {
		const data = Float32Array.from(
			{ length: FRAME },
			(_, i) => Math.sin((2 * Math.PI * 440 * (samples + i)) / RATE) / 4,
		);
		const tone = new AudioData({
			format: "f32-planar",
			sampleRate: RATE,
			numberOfFrames: FRAME,
			numberOfChannels: 1,
			timestamp: Math.round((samples / RATE) * 1_000_000),
			data,
		});
		audio.encode(tone);
		tone.close();
	}
}, 1000 / FPS);

const watch = document.querySelector("moq-watch");
const ui = document.querySelector("moq-watch-ui")?.shadowRoot;
if (!watch || !ui) throw new Error("missing the player");
watch.catalog = {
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
};
// A connection that never dials, standing in for one whose relay carries the broadcast in this page.
const connection = new Moq.Connection({ enabled: false });
// Its own effects start on the disabled inputs, so replacing them here never reaches them.
await new Promise((resolve) => setTimeout(resolve));
watch.connection = Object.assign(connection, {
	enabled: new Signals.Signal(true),
	url: new Signals.Signal(new URL("https://relay.test/")),
	status: new Signals.Signal("connected"),
	origin: new Signals.Signal(origin),
});

const shown = (selector: string) => {
	const element = ui.querySelector(selector);
	return element?.checkVisibility() ? element.getBoundingClientRect() : undefined;
};
setInterval(() => {
	const prompt = shown(".tap-for-sound");
	const report: Report = {
		context: watch.audio.out.context.peek()?.state,
		stalled: watch.audio.out.stalled.peek(),
		audio: watch.audio.out.timestamp.peek()?.asMillis() ?? 0,
		video: watch.video.out.timestamp.peek()?.asMillis() ?? 0,
		spinner: !!shown(".buffering"),
		prompt: prompt && { x: prompt.x + prompt.width / 2, y: prompt.y + prompt.height / 2 },
	};
	console.log(`report ${JSON.stringify(report)}`);
}, 50);
