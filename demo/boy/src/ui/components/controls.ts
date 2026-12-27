import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type { CardState } from "../state.ts";

// Listeners here let events bubble: the game resumes audio on the first gesture that reaches the document.

/** All game controls: D-pad, A/B, Start/Select, Mute, Volume, Reset, Key hints. */
export function controls(parent: Effect, state: CardState): HTMLElement {
	const { game } = state;

	const back = DOM.create(
		"button",
		{ type: "button", className: "boy__back-btn" },
		DOM.create("span", { attributes: { "aria-hidden": "true" } }, "←"),
		" Back",
	);
	parent.event(back, "click", () => game.expanded.set(undefined));

	const button = (className: string, label: string, name: string) =>
		gameButton(parent, state, { className, label, name });

	const mute = DOM.create("button", { type: "button", className: "boy__util-btn" });
	parent.event(mute, "click", () => game.userMuted.update((muted) => !muted));
	parent.run((effect) => {
		const muted = effect.get(game.userMuted);
		mute.classList.toggle("boy__util-btn--unmuted", !muted);
		mute.textContent = muted ? "Unmute" : "Mute";
	});

	const reset = DOM.create("button", { type: "button", className: "boy__util-btn boy__util-btn--reset" }, "Reset");
	parent.event(reset, "click", () => game.sendCommand({ type: "reset" }));

	return DOM.create(
		"div",
		{ className: "boy__controls" },
		back,
		DOM.create(
			"div",
			{ className: "boy__dpad" },
			button("boy__dpad-btn boy__dpad-up", "\u25B2", "up"),
			button("boy__dpad-btn boy__dpad-left", "\u25C4", "left"),
			button("boy__dpad-btn boy__dpad-right", "\u25BA", "right"),
			button("boy__dpad-btn boy__dpad-down", "\u25BC", "down"),
		),
		DOM.create(
			"div",
			{ className: "boy__ab-buttons" },
			button("boy__ab-btn", "B", "b"),
			button("boy__ab-btn", "A", "a"),
		),
		DOM.create(
			"div",
			{ className: "boy__meta-buttons" },
			button("boy__meta-btn", "Select", "select"),
			button("boy__meta-btn", "Start", "start"),
		),
		volume(parent, state),
		DOM.create("div", { className: "boy__util-buttons" }, mute, reset),
		DOM.create(
			"div",
			{ className: "boy__key-hints" },
			DOM.create("div", {}, "Arrows or WASD: D-pad"),
			DOM.create("div", {}, "Z: B \u00a0 X: A"),
			DOM.create("div", {}, "Enter: Start \u00a0 Shift: Select"),
			DOM.create("div", {}, "Esc: Back"),
		),
	);
}

function volume(parent: Effect, { game }: CardState): HTMLElement {
	const label = DOM.create("span", { className: "boy__volume-label" });
	const slider = DOM.create("input", {
		type: "range",
		className: "boy__volume-slider",
		min: "0",
		max: "100",
		attributes: { "aria-label": "Volume" },
	});
	parent.event(slider, "input", () => game.volume.set(slider.valueAsNumber / 100));
	parent.run((effect) => {
		const percent = Math.round(effect.get(game.volume) * 100);
		label.textContent = `Vol ${percent}`;
		slider.value = `${percent}`;
	});

	return DOM.create("div", { className: "boy__volume" }, label, slider);
}

/** A local press fills the key. A remote press adds a ring and a count. */
function gameButton(
	parent: Effect,
	{ game, players }: CardState,
	{ className, label, name }: { className: string; label: string; name: string },
): HTMLElement {
	const count = DOM.create("span", { className: "boy__press-count" });
	const button = DOM.create(
		"button",
		{ type: "button", className, dataset: { button: name }, attributes: { "aria-label": name } },
		label,
		count,
	);

	const press = () => {
		game.heldButtons.add(name);
		game.sendButtons();
	};
	const release = () => {
		game.heldButtons.delete(name);
		game.sendButtons();
	};

	parent.event(button, "mousedown", press);
	parent.event(button, "mouseup", release);
	parent.event(button, "mouseleave", () => {
		if (game.heldButtons.has(name)) release();
	});

	// Cancelling a touch stops the browser from emulating the mouse events above.
	const touch = (handler: () => void) => (e: Event) => {
		e.preventDefault();
		handler();
	};
	parent.event(button, "touchstart", touch(press));
	parent.event(button, "touchend", touch(release));
	parent.event(button, "touchcancel", touch(release));

	const input = parent.computed((effect) => effect.get(players).button(name));
	parent.run((effect) => {
		const { selfPressed = false, combined = false, otherPlayers: others = [] } = effect.get(input) ?? {};

		button.classList.toggle("boy__btn--active", selfPressed);
		button.classList.toggle("boy__btn--combined", combined && !selfPressed);
		button.classList.toggle("boy__btn--remote", others.length > 0);
		button.style.setProperty("--player", others[0]?.color ?? "");
		button.ariaPressed = `${selfPressed}`;

		if (others.length > 0) {
			button.setAttribute("aria-description", `Held on command routes ${others.map((p) => p.id).join(", ")}`);
		} else {
			button.removeAttribute("aria-description");
		}

		count.hidden = others.length === 0;
		count.textContent = `+${others.length}`;
	});

	return button;
}
