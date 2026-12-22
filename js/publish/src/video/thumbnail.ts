import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { type Broadcast, Time } from "@moq/net";
import type { Effect } from "@moq/signals";
import { canvasPresentationTransform, latestFrame, rotateDimensions } from "@moq/video";
import type { CatalogProducer } from "../catalog.ts";
import * as MediaClock from "../media-clock.ts";
import type { Capture } from "./capture.ts";

/** Serve one still per join or refresh, sharing the device across the simulcast ladder. */
export function thumbnail(
	effect: Effect,
	active: Broadcast.Producer,
	catalog: CatalogProducer,
	capture: Capture,
	rotation: number,
	flip: boolean,
	name: string,
) {
	const display = effect.get(capture.out.display);
	const frames = effect.get(capture.out.frames);
	if (!display || !frames) return;
	const size = rotateDimensions(display, rotation);
	const scale = Math.min(1, 320 / Math.max(size.width, size.height));
	const width = Math.max(1, Math.round(size.width * scale));
	const height = Math.max(1, Math.round(size.height * scale));
	const track = active.createTrack(name, {
		maxAge: Duration.ZERO,
		timescale: Time.Timescale.MICRO,
		priority: Catalog.PRIORITY.video,
		refresh: { interval: Duration.secs(5) },
	});
	if (!track) throw new Error("thumbnail track already exists");
	const open: { group?: ReturnType<typeof track.appendGroup>; timestamp?: Time.Timestamp } = {};
	effect.cleanup(() => {
		if (open.group && open.timestamp) open.group.finishAt(BigInt(open.timestamp.value));
		track.finish();
		track.close();
	});
	catalog.mutate((root) => {
		root.thumbnail ??= { renditions: {} };
		root.thumbnail.renditions[name] = {
			mime: "image/jpeg",
			width: Catalog.u53(width),
			height: Catalog.u53(height),
		};
	});
	const unlist = () =>
		catalog.mutate((root) => {
			if (!root.thumbnail) return;
			delete root.thumbnail.renditions[name];
			if (!Object.keys(root.thumbnail.renditions).length) delete root.thumbnail;
		});
	effect.cleanup(unlist);

	const demand = track.demand();
	effect.run((watch) => {
		if (!watch.get(demand.wanted)) return;

		watch.run((request) => {
			if (!request.get(demand.refresh)) return;
			const latest = latestFrame(request, frames);
			request.spawn(async () => {
				try {
					while (!latest.peek()) {
						await request.race([latest.changed()]);
						if (request.abort.aborted) return;
					}
					const frame = latest.peek();
					if (!frame || !demand.wanted.peek()) return;
					const canvas = new OffscreenCanvas(width, height);
					const context = canvas.getContext("2d");
					if (!context) throw new Error("thumbnail needs Canvas2D");
					const presentation = canvasPresentationTransform({ width, height }, { rotation, flip });
					context.setTransform(...presentation.matrix);
					context.drawImage(frame, 0, 0, presentation.source.width, presentation.source.height);
					const timestamp = Time.Timestamp.fromMicros(Math.floor(MediaClock.now().asMicros()));
					const blob = await canvas.convertToBlob({ type: "image/jpeg" });
					if (blob.type !== "image/jpeg") throw new Error("JPEG encoding unavailable");
					const payload = new Uint8Array(await blob.arrayBuffer());
					if (request.abort.aborted || !demand.wanted.peek()) return;
					if (open.group && open.timestamp) open.group.finishAt(BigInt(timestamp.value));
					open.timestamp = timestamp;
					open.group = track
						.appendGroup({
							payload,
							timestamp,
						});
				} catch (error) {
					if (!request.abort.aborted) {
						unlist();
						track.close();
						throw error;
					}
				}
			});
		});
	});
}
