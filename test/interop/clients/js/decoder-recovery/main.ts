/** A live two-rendition broadcast whose chunks a test can corrupt on their way into the real decoder. @module */
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Moq from "@moq/net";
import "@moq/watch/element";
import "@moq/watch/ui";
import { Signals } from "@moq/watch";
import type MoqWatch from "@moq/watch/element";

declare global {
	interface Window {
		/** The chunks to corrupt of each rendition's width: the next so many of a type, in order. */
		corrupt: Record<number, EncodedVideoChunkType[]>;
		/** The coded width of every codec opened, in order. */
		opened: number[];
		watch: MoqWatch;
	}
}

const RENDITIONS = {
	hd: { width: 640, height: 360 },
	sd: { width: 320, height: 180 },
};
const FPS = 25;

window.corrupt = {};
window.opened = [];

// Garbage in place of a chunk makes the browser's own decoder fail. Each codec is told apart by the
// aspect its rendition declares, which the player passes through.
const Native = window.VideoDecoder;
window.VideoDecoder = class extends Native {
	#width = 0;
	override configure(config: VideoDecoderConfig) {
		if (this.#width === 0) {
			this.#width = config.displayAspectWidth ?? 0;
			window.opened.push(this.#width);
		}
		super.configure(config);
	}
	override decode(chunk: EncodedVideoChunk) {
		const next = window.corrupt[this.#width];
		if (next?.[0] !== chunk.type) return super.decode(chunk);
		next.shift();
		const data = new Uint8Array(64).fill(0xff);
		super.decode(new EncodedVideoChunk({ type: chunk.type, timestamp: chunk.timestamp, data }));
	}
};

const origin = new Moq.Origin.Producer();
const { broadcast } = origin.route(Moq.Path.from("live"));
const start = performance.now();
const encoders = Object.entries(RENDITIONS).map(([name, { width, height }]) => {
	const track = broadcast.createTrack(name, { timescale: Moq.Time.Timescale.MICRO });
	if (!track) throw new Error("the track already exists");
	const producer = new Container.Legacy.Producer(track, new Container.Legacy.Format("video"));
	const canvas = new OffscreenCanvas(width, height);
	const context = canvas.getContext("2d");
	if (!context) throw new Error("no canvas context");
	const encoder = new VideoEncoder({
		output: (chunk) => {
			const data = new Uint8Array(chunk.byteLength);
			chunk.copyTo(data);
			producer.encode(data, Duration.micros(chunk.timestamp), chunk.type === "key");
		},
		error: (error) => {
			throw error;
		},
	});
	encoder.configure({ codec: "vp8", width, height, bitrate: 500_000, latencyMode: "realtime" });
	return { name, canvas, context, encoder };
});
let count = 0;
setInterval(() => {
	const timestamp = Math.round((performance.now() - start) * 1000);
	for (const { name, canvas, context, encoder } of encoders) {
		context.fillStyle = name === "hd" ? "#146" : "#164";
		context.fillRect(0, 0, canvas.width, canvas.height);
		context.fillStyle = "white";
		context.font = `${canvas.height / 4}px sans-serif`;
		context.fillText(`${name} ${count}`, canvas.width / 8, canvas.height / 3);
		const frame = new VideoFrame(canvas, { timestamp });
		encoder.encode(frame, { keyFrame: count % FPS === 0 });
		frame.close();
	}
	count++;
}, 1000 / FPS);

const watch = document.querySelector("moq-watch");
if (!watch) throw new Error("missing the player");
window.watch = watch;
watch.catalog = {
	video: {
		renditions: Object.fromEntries(
			Object.entries(RENDITIONS).map(([name, { width, height }]) => [
				name,
				Catalog.VideoConfigSchema.parse({
					codec: "vp8",
					container: { kind: "legacy" },
					codedWidth: width,
					codedHeight: height,
					displayAspectWidth: width,
					displayAspectHeight: height,
				}),
			]),
		),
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
