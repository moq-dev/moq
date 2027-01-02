// Finite media fixture and finish observations for the existing browser client.
import { Duration, sleep } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import { readFinish } from "../../js-native/finish";
import { FINISH_EVENT } from "./contract";

/** How long the publisher keeps its finished broadcast up for the late readers. */
const LINGER = Duration.millis(10_000);

export interface FinishState {
	ready: boolean;
	ended: boolean;
	lingerUs?: number;
	result?: string;
	error?: string;
}

interface Control {
	read(): void;
	acknowledge(): void;
	close(): void;
}

declare global {
	interface Window {
		interopFinish?: Control;
	}
}

export function finish(
	role: string,
	url: string,
	path: string,
	version: string | null,
	frames: number,
	timeout: number,
): void {
	let releaseRead = () => {};
	let releaseAck = () => {};
	const read = new Promise<void>((resolve) => {
		releaseRead = resolve;
	});
	const ack = new Promise<void>((resolve) => {
		releaseAck = resolve;
	});
	const origin = new Moq.Origin.Producer();
	let connection: Moq.Connection.Session | undefined;
	const state: FinishState = { ready: false, ended: false };
	const report = (update: Partial<FinishState>) => {
		console.debug(FINISH_EVENT + JSON.stringify(Object.assign(state, update)));
	};
	window.interopFinish = {
		read: () => releaseRead(),
		acknowledge: () => releaseAck(),
		close: () => {
			connection?.close();
			origin.close();
		},
	};
	void (async () => {
		connection = await Moq.Connection.connect({
			url: new URL(url),
			consume: origin,
			publish: origin.consume(),
			websocket: false,
			...(version ? { versions: [version] } : {}),
		});
		if (role === "finish-subscribe") {
			report({ ready: true });
			await read;
			report({ result: await readFinish(origin, path, frames, Duration.millis(timeout)) });
			return;
		}
		const broadcastRoute = origin.route(Moq.Path.from(path), { hidden: true });
		const broadcast = broadcastRoute.broadcast;
		const config: Catalog.VideoConfig = {
			codec: "avc1.42001e",
			codedWidth: Catalog.u53(320),
			codedHeight: Catalog.u53(240),
			container: { kind: "legacy" },
		};
		// Late readers read the finished video from group 0.
		const track = broadcast.createTrack("video", {
			timescale: Moq.Time.Timescale.MICRO,
			maxAge: null,
			priority: Catalog.PRIORITY.video,
		});
		if (!track) throw new Error("the track already exists");
		const media = new Container.Legacy.Producer(track, new Container.Legacy.Format(config));
		let encodingError: Error | undefined;
		const encoder = new VideoEncoder({
			output: (chunk) => media.encode(chunk, Duration.micros(chunk.timestamp), chunk.type === "key"),
			error: (error) => {
				encodingError = error;
			},
		});
		try {
			encoder.configure({
				codec: config.codec,
				width: 320,
				height: 240,
				bitrate: 300_000,
				framerate: 30,
				avc: { format: "annexb" },
			});
			const canvas = new OffscreenCanvas(320, 240);
			const context = canvas.getContext("2d");
			if (!context) throw new Error("no fixture canvas");
			for (let index = 0; index < frames; index++) {
				context.fillStyle = `rgb(${index * 20},80,160)`;
				context.fillRect(0, 0, 320, 240);
				const frame = new VideoFrame(canvas, { timestamp: Math.round((index * 1_000_000) / 30) });
				try {
					encoder.encode(frame, { keyFrame: index === 0 });
				} finally {
					frame.close();
				}
			}
			await encoder.flush();
			if (encodingError) throw encodingError;
		} finally {
			encoder.close();
		}
		media.finish();
		const catalogTrack = broadcast.createTrack(Catalog.TRACK, {
			timescale: Moq.Time.Timescale.MILLI,
			priority: Catalog.PRIORITY.catalog,
		});
		if (!catalogTrack) throw new Error("the track already exists");
		// One snapshot, then the track finishes with the media.
		const catalog = new Json.Snapshot.Producer<Catalog.Root>({ track: catalogTrack, deltas: false });
		catalog.update(
			Catalog.encode({ video: { renditions: { video: config } } }),
			Json.next(catalogTrack, Moq.Time.Timestamp.fromInstant(Moq.Clock.now())),
		);
		catalog.finish();
		broadcastRoute.announce();
		// Keep the finished broadcast up for the late readers, then take it offline.
		report({ ready: true, lingerUs: LINGER.asMicros() });
		await sleep(LINGER);
		broadcast.close();
		const healthRoute = origin.route(Moq.Path.from(`${path}.health`), { hidden: true });
		const health = healthRoute.broadcast;
		const healthTrack = health.createTrack("live");
		if (!healthTrack) throw new Error("the track already exists");
		const group = healthTrack.appendGroup({
			payload: new TextEncoder().encode("session-alive"),
			timestamp: Moq.Time.Timestamp.unscaled((healthTrack.largest()?.group ?? -1n) + 1n),
		});
		group.finish();
		healthTrack.finish();
		healthTrack.close();
		healthRoute.announce();
		report({ ended: true });
		await ack;
		health.close();
		report({ result: "finish acknowledged" });
	})().catch((error) => {
		report({ error: error instanceof Error ? error.message : String(error) });
	});
}
