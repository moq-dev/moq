import { Duration } from "@moq/clock";
import type * as Catalog from "@moq/hang/catalog";
import { Legacy } from "@moq/hang/container";
import { Origin, Path, Time } from "@moq/net";
import { Signal } from "@moq/signals";
import { Broadcast } from "../../../js/watch/src/broadcast";
import { Sync } from "../../../js/watch/src/sync";
import { Renderer } from "../../../js/watch/src/text/renderer";
import { Source } from "../../../js/watch/src/text/source";

/** Caption selection controls exercised by the browser harness. */
function captions() {
	const origin = new Origin.Producer();
	const producerRoute = origin.route(Path.from("captions"), { hidden: true });
	const producer = producerRoute.broadcast;
	const textCatalog: NonNullable<Catalog.Root["text"]> = { renditions: {} };
	const catalog: Catalog.Root = { text: textCatalog };
	for (const [name, format, text] of [
		["first", "utf8", "First caption"],
		["second", "utf8", "Second caption"],
		["colored", "vtt", "WEBVTT\n\n00:01.000 --> 00:10.000\n<c.yellow.bg_blue>Color</c>\n"],
	] as const) {
		textCatalog.renditions[name] = { format, role: "subtitle", container: { kind: "legacy" } };
		const track = producer.createTrack(name);
		if (!track) throw new Error("the track already exists");
		const group = track.appendGroup({
			payload: Legacy.encodeFrame(new TextEncoder().encode(text), Duration.micros(1_000_000)),
			timestamp: Time.Timestamp.unscaled(0n),
		});
		group.finish();
	}
	producerRoute.announce();
	const broadcast = new Broadcast({ origin, name: Path.from("captions"), catalogFormat: "manual", catalog });
	const target = new Signal<string | undefined>(undefined);
	const source = new Source({ broadcast, target });
	const sync = new Sync({ delay: Duration.ZERO });
	// Stands in for the media that anchors the clock the cues show against.
	const media = sync.track({ target: new Signal<Duration | undefined>(undefined) });
	media.received(Duration.millis(1000));
	const container = document.createElement("div");
	container.id = "captions";
	let frame: HTMLIFrameElement | undefined;
	const renderer = new Renderer({ source, sync, container });
	return {
		attach() {
			document.body.append(container);
		},
		select(name?: string) {
			target.set(name);
		},
		move() {
			frame = document.createElement("iframe");
			document.body.append(frame);
			frame.contentDocument?.body.append(container);
		},
		container,
		close() {
			renderer.close();
			source.close();
			broadcast.close();
			media.close();
			sync.close();
			producer.close();
			origin.close();
			frame?.remove();
		},
	};
}

declare global {
	interface Window {
		captions: ReturnType<typeof captions>;
		startCaptions(detached?: boolean): void;
	}
}
window.startCaptions = (detached = false) => {
	window.captions = captions();
	if (!detached) window.captions.attach();
};
