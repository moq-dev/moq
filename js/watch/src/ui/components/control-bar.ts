import { fullscreenButton, settingsButton } from "@moq/browser/ui";
import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";
import type { UiState } from "../state.ts";
import { captionsButton } from "./captions-button.ts";
import { liveBadge } from "./live-badge.ts";
import { playPauseButton } from "./play-pause.ts";
import { volumeSlider } from "./volume-slider.ts";

/** The bottom control bar: essentials on the left, settings + fullscreen on the right. */
export function controlBar(parent: Effect, watch: MoqWatch, state: UiState, player: HTMLElement): HTMLElement {
	const bar = DOM.create("div", { className: "controls" });

	const left = DOM.create("div", { className: "controls-group" });
	left.append(playPauseButton(parent, watch), volumeSlider(parent, watch), liveBadge(parent, watch, state));

	const spacer = DOM.create("div", { className: "controls-spacer" });

	const right = DOM.create("div", { className: "controls-group" });
	right.append(captionsButton(parent, watch), settingsButton(parent, state.panel), fullscreenButton(parent, player));

	bar.append(left, spacer, right);
	return bar;
}
