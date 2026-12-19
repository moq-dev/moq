import * as Json from "@moq/json";
import * as Moq from "@moq/net";
import type { TruckStatus } from "./schemas.ts";
import type { Truck } from "./truck.ts";

/** Disconnected fixtures, loaded only by Vite's development server at ?preview. */
export function populatePreview(add: (path: Moq.Path.Valid) => Truck) {
	const cleanup: (() => void)[] = [];
	for (const [index, pose] of [
		{ x: 30, y: 20, yaw: 0, speed: 5.4 },
		{ x: 95, y: -60, yaw: 10, speed: 3.8 },
		{ x: -40, y: 90, yaw: 90, speed: 0 },
	].entries()) {
		const truck = add(Moq.Path.from(`carla/truck${index + 1}/front.hang`));
		const origin = new Moq.Broadcast.Producer();
		const track = origin.createTrack("status", { compression: "deflate" });
		if (!track) throw new Error("the status track already exists");
		const producer = new Json.Snapshot.Producer<TruckStatus>({ track });
		(truck.broadcast.out.active as Moq.Signals.Signal<Moq.Broadcast.Consumer | undefined>).set(origin.consume());
		producer.update(
			{
				accepted: { steering: 0, throttle: 0, brake: 1, gear: "neutral" },
				measured: {
					steering: 0.15,
					throttle: index === 2 ? 0 : 0.35,
					brake: index === 2 ? 1 : 0,
					gear: "forward",
				},
				autonomy: index === 0 ? "manual" : "autonomous",
				drivers:
					index === 0
						? {
								alex: { steering: -0.42, throttle: 0.78, brake: 0, gear: "forward", sequence: 16 },
								jo: { steering: 0.65, throttle: 0, brake: 0.4, gear: "reverse", sequence: 8 },
							}
						: {},
				estopped: false,
				map: "Town10HD_Opt",
				pose,
				media_pipeline: {},
			},
			// The status track is scale-less, so the write names the group it opens.
			Moq.Time.Timestamp.unscaled(0n),
		);
		cleanup.push(() => {
			producer.finish();
			origin.close();
		});
	}
	return () => {
		for (const close of cleanup) close();
	};
}
