/**
 * Real watch controls with deterministic player state, so a stall needs no relay or wall clock.
 * @module
 */
import { Effect } from "@moq/signals";
import { observeState } from "../../../../../js/watch/src/state";
import { fakePlayer } from "../../../../../js/watch/src/state.test-util";
import { bufferingIndicator } from "../../../../../js/watch/src/ui/components/buffering-indicator";
import { centerPlay } from "../../../../../js/watch/src/ui/components/center-play";
import { playPauseButton } from "../../../../../js/watch/src/ui/components/play-pause";
import styles from "../../../../../js/watch/src/ui/styles/index.css?inline";

const fake = fakePlayer();
const { paused } = fake.controls;
// Hold either stall indefinitely, without audio devices, networking, or timers.
const video = new URL(location.href).searchParams.has("video");
fake[video ? "video" : "audio"].out.stalled.set(true);
const effect = new Effect();
const watch = {
	out: { state: observeState(effect, fake) },
	controls: fake.controls,
	get paused() {
		return paused.peek();
	},
	set paused(value: boolean) {
		paused.set(value);
	},
};

const root = document.body.attachShadow({ mode: "open" });
const style = document.createElement("style");
style.textContent = styles;
const player = document.createElement("div");
player.className = "player";
player.style.cssText = "width: 640px; height: 360px";
const center = document.createElement("div");
center.className = "center";
center.append(centerPlay(effect, watch), bufferingIndicator(effect, watch));
player.append(center);
root.append(style, player, playPauseButton(effect, watch));
new Effect((effect) => {
	document.body.dataset.paused = String(effect.get(paused));
});
