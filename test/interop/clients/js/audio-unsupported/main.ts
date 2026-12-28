/** The shipped play button and unsupported notice over real decoder probes of a refused audio codec. @module */
import * as Catalog from "@moq/hang/catalog";
import { Audio, Broadcast, Net, Signals, Video } from "@moq/watch";
import { fakePlayer } from "../../../../../js/watch/src/state.test-util.ts";
import { observeState } from "../../../../../js/watch/src/state.ts";
import { centerPlay } from "../../../../../js/watch/src/ui/components/center-play.ts";
import { unsupportedIndicator } from "../../../../../js/watch/src/ui/components/unsupported-indicator.ts";

// A well-formed config naming a codec no browser decodes, so `AudioDecoder.isConfigSupported` refuses it.
const refused = Catalog.AudioConfigSchema.parse({
	codec: "x-refused",
	sampleRate: 48000,
	numberOfChannels: 2,
	container: { kind: "legacy" },
});
const catalog = new Signals.Signal<Catalog.Root | undefined>({ audio: { renditions: { mic: refused } } });
// No origin to read: the page supplies the catalog.
const broadcast = new Broadcast({
	origin: undefined,
	name: Net.Path.from("unsupported"),
	catalogFormat: "manual",
	catalog,
});
const audio = new Audio.Source({ broadcast });
const video = new Video.Source({ broadcast, target: { width: 640, height: 360, bitrate: 1000000 } });

const effect = new Signals.Effect();
// Only the player around them is a stand-in; the sources, the state, and both components are the shipped ones.
const player = fakePlayer();
player.controls.paused.set(true);
const state = observeState(effect, {
	...player,
	audio: { ...player.audio, source: audio },
	video: { ...player.video, source: video },
});
const watch = { out: { state }, paused: true };
effect.cleanup(() => {
	audio.close();
	video.close();
	broadcast.close();
});
effect.event(window, "pagehide", () => effect.close());
document.body.append(centerPlay(effect, watch), unsupportedIndicator(effect, watch));
effect.run((effect) => {
	document.body.dataset.audioError = effect.get(audio.out.error)?.name ?? "";
	document.body.dataset.video = effect.get(video.out.track) ?? "";
});
effect.event(document.querySelector("#video") as HTMLButtonElement, "click", () =>
	catalog.update((c) => ({
		...c,
		video: {
			renditions: {
				picture: Catalog.VideoConfigSchema.parse({
					codec: "vp8",
					codedWidth: 640,
					codedHeight: 360,
					container: { kind: "legacy" },
				}),
			},
		},
	})),
);
