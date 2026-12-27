import * as DOM from "@moq/browser/ui/dom";
import { Duration } from "@moq/clock";
import type { Effect } from "@moq/signals";
import type { CardState } from "../state.ts";

/** Right-side panel showing location, encoding stats, buffer slider, and per-viewer latency. */
export function statsPanel(parent: Effect, state: CardState): HTMLElement {
	return DOM.create(
		"div",
		{ className: "boy__stats" },
		location(parent, state),
		buffer(parent, state),
		encoding(parent, state),
		DOM.create(
			"div",
			{ className: "boy__stats-note" },
			"Emulation and encoding are paused when there are no viewers. Try muting or tabbing away!",
		),
		latency(parent, state),
	);
}

function location(parent: Effect, { game }: CardState): HTMLElement {
	const value = DOM.create("div", { className: "boy__location-value" });
	const root = DOM.create(
		"div",
		{ className: "boy__location" },
		DOM.create("div", { className: "boy__location-label" }, "Emulator Location"),
		value,
	);

	parent.run((effect) => {
		const text = effect.get(game.status)?.location;
		root.hidden = !text;
		value.textContent = text ?? "";
	});

	return root;
}

function buffer(parent: Effect, { game }: CardState): HTMLElement {
	const label = DOM.create("span", { className: "boy__jitter-label" });
	const slider = DOM.create("input", { type: "range", className: "boy__jitter-slider", min: "0", max: "500" });
	parent.event(slider, "input", () => game.delay.set(Duration.millis(slider.valueAsNumber)));
	parent.run((effect) => {
		const ms = Math.round(effect.get(game.sync.out.delay).asMillis());
		label.textContent = `Buffer: ${ms}ms`;
		slider.value = `${ms}`;
	});

	return DOM.create("label", { className: "boy__jitter" }, label, slider);
}

function encoding(parent: Effect, { game }: CardState): HTMLElement {
	const root = DOM.create("div", { className: "boy__stats-list" });

	const stats = parent.computed((effect) => effect.get(game.status)?.stats);
	parent.run((effect) => {
		const current = effect.get(stats);
		root.hidden = !current;
		if (!current) return;

		const wall = current.wall_secs;
		const row = (label: string, secs: number) => {
			const percent = wall > 0 ? Math.round((secs / wall) * 100) : 0;
			return entry("boy__stats-entry", label, `${secs}s (${percent}%)`);
		};
		root.replaceChildren(
			DOM.create("div", { className: "boy__stats-header" }, `Uptime (${wall}s)`),
			row("Emulation", current.emulation_secs),
			row("Video", current.video_secs),
			row("Audio", current.audio_secs),
		);
	});

	return root;
}

function latency(parent: Effect, { game, players }: CardState): HTMLElement {
	const root = DOM.create("div", { className: "boy__latency-list" });

	parent.run((effect) => {
		root.hidden = effect.get(players).total === 0;
	});

	const entries = parent.computed((effect) => {
		const id = effect.get(game.viewerId);
		return (id && effect.get(game.status)?.latency[id]) || [];
	});
	parent.run((effect) => {
		const rows = (effect.get(entries) ?? []).map(({ label, ms }) => entry("boy__latency-entry", label, `${ms}ms`));
		if (rows.length === 0) {
			rows.push(
				DOM.create("div", { className: "boy__stats-note" }, "Press a button to see your latency breakdown."),
			);
		}
		root.replaceChildren(DOM.create("div", { className: "boy__latency-header" }, "Your latency"), ...rows);
	});

	return root;
}

function entry(className: string, label: string, value: string): HTMLElement {
	return DOM.create("div", { className }, DOM.create("span", {}, label), DOM.create("span", {}, value));
}
