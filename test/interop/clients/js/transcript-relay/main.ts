/** Exercise the watch renderer while the receiving hop still has an open group. @module */
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Broadcast, Time } from "@moq/net";
import { Signal } from "@moq/signals";
import type { Broadcast as WatchBroadcast } from "../../../../../js/watch/src/broadcast.ts";
import { Sync } from "../../../../../js/watch/src/sync.ts";
import { Renderer, Source } from "../../../../../js/watch/src/text/index.ts";

const relay = new Broadcast.Producer();
const remote = relay.consume();
const track = relay.createTrack("speech", { timescale: Time.Timescale.MILLI });
if (!track) throw new Error("could not create transcript track");
const frame = (id: number, start: number, end: number, text: string) => ({
	timestamp: Time.Timestamp.fromMillis(start * 1000),
	payload: new TextEncoder().encode(JSON.stringify({ id, start, end, text, final: true })),
});
const group = track.appendGroup(frame(0, 8, 10.75, "history"));
const config = Catalog.TextConfigSchema.parse({ format: "transcript", container: { kind: "raw" }, delay: 2500 });
const catalog = new Signal<Catalog.Root>({ text: { renditions: { speech: config } } });
const sync = new Sync();
const broadcast = {
	out: { catalog, active: new Signal(remote) },
	in: { sync: new Signal(sync) },
	origin: new Signal({ start: Duration.ZERO, id: 0 }),
	relativeBroadcast: () => remote,
} as unknown as WatchBroadcast;
const source = new Source({
	broadcast,
	target: "speech",
});
sync.now = () => Duration.millis(13500);
const container = document.body.appendChild(document.createElement("div"));
const renderer = new Renderer({ source, sync, container });
try {
	// A malformed revision on the same group cannot prevent the live caption that follows it.
	group.writeFrame({ timestamp: Time.Timestamp.fromSecs(10), payload: new TextEncoder().encode("{}") });
	// The next valid revision ends exactly one advertised delay behind the playhead.
	group.writeFrame(frame(1, 10.75, 11, "late"));
	const visible = await new Promise<string>((resolve) => {
		const observer = new MutationObserver(() => {
			if (!container.textContent) return;
			observer.disconnect();
			resolve(container.textContent);
		});
		observer.observe(container, { subtree: true, childList: true });
	});
	document.body.dataset.visible = visible;
} finally {
	group.finishAt(11000n);
	renderer.close();
	source.close();
	sync.close();
	remote.close();
	relay.close();
}
