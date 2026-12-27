import { fullscreenButton, settingsButton } from "@moq/browser/ui";
import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type MoqPublish from "../../element.ts";
import type { UiState } from "../state.ts";
import { audioToggle } from "./audio-toggle.ts";
import { statusBadge } from "./status-badge.ts";
import { videoToggle } from "./video-toggle.ts";

/** The bottom control bar: capture toggles + status on the left, settings + fullscreen on the right. */
export function controlBar(parent: Effect, publish: MoqPublish, state: UiState, player: HTMLElement): HTMLElement {
	const bar = DOM.create("div", { className: "controls" });

	const left = DOM.create("div", { className: "controls-group" });
	left.append(audioToggle(parent, publish), videoToggle(parent, publish), statusBadge(parent, publish));

	const spacer = DOM.create("div", { className: "controls-spacer" });

	const right = DOM.create("div", { className: "controls-group" });
	right.append(settingsButton(parent, state.panel), fullscreenButton(parent, player));

	bar.append(left, spacer, right);
	return bar;
}
