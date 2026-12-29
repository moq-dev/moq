import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type MoqWatch from "../../element.ts";

const SPEEDS = [0.5, 1, 2, 4, 8, 16];

/** The Speed tab: choose how fast DVR playback moves. */
export function speedTab(parent: Effect, watch: Pick<MoqWatch, "controls">): HTMLElement {
	const container = DOM.create("div", { className: "tab-body speed" });

	const chips = DOM.create("div", { className: "speed-presets" });
	const buttons = SPEEDS.map((speed) => {
		const chip = DOM.create("button", { className: "chip", type: "button" }, `${speed}x`);
		parent.event(chip, "click", () => watch.controls.speed.set(speed));
		chips.appendChild(chip);
		return { speed, chip };
	});

	parent.run((effect) => {
		const current = effect.get(watch.controls.speed);
		for (const { speed, chip } of buttons) {
			chip.classList.toggle("chip--active", speed === current);
			chip.setAttribute("aria-pressed", String(speed === current));
		}
	});

	const hint = DOM.create(
		"div",
		{ className: "tab-hint" },
		"Sound plays only at 1x. Past 4x, the picture steps through stills. Catching up with the live edge returns to 1x.",
	);

	container.append(chips, hint);
	return container;
}
