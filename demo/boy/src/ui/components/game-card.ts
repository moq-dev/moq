import * as DOM from "@moq/browser/ui/dom";
import type { Effect } from "@moq/signals";
import type { Game } from "../../game.ts";
import { KEY_MAP } from "../../game.ts";
import { type CardState, cardState } from "../state.ts";
import { controls } from "./controls.ts";
import { statsPanel } from "./stats-panel.ts";

/** One game: its screen and players, plus the side panels while expanded. */
export function gameCard(parent: Effect, game: Game): HTMLElement {
	const state = cardState(parent, game);

	const canvas = DOM.create("canvas", { className: "boy__video", tabIndex: 0 });
	parent.event(canvas, "click", () => game.expanded.set(game.sessionId));
	parent.event(canvas, "keydown", (e) => {
		if (e.key !== " ") return;
		e.preventDefault();
		game.expanded.set(game.sessionId);
	});

	const card = DOM.create(
		"div",
		{ className: "boy__card" },
		DOM.create("div", { className: "boy__screen" }, canvas, playerBar(parent, state)),
	);
	parent.event(card, "mouseenter", () => game.hovered.set(true));
	parent.event(card, "mouseleave", () => game.hovered.set(false));

	parent.run((effect) => {
		const expanded = effect.get(state.expanded);
		card.classList.toggle("boy__card--expanded", expanded);
		if (!expanded) return;

		DOM.render(effect, card, [
			DOM.create("div", { className: "boy__panel boy__panel--left" }, controls(effect, state)),
			DOM.create("div", { className: "boy__panel boy__panel--right" }, statsPanel(effect, state)),
		]);
	});

	keyboard(parent, state);

	// The game wires its canvas into the renderer.
	game.canvas.set(canvas);

	return card;
}

/** Page-wide keys play whichever game is expanded or hovered. */
function keyboard(parent: Effect, { game, expanded }: CardState) {
	const isActive = () => expanded.peek() || game.hovered.peek();

	// An arrow and its WASD alias can hold the same direction at once.
	const held = new Map<string, string>();
	const release = () => {
		held.clear();
		if (game.heldButtons.size === 0) return;
		game.heldButtons.clear();
		game.sendButtons();
	};

	parent.event(document, "keydown", (e) => {
		if (!isActive()) return;
		if (e.ctrlKey || e.metaKey || e.altKey) return;

		const button = KEY_MAP[e.key];
		if (button) {
			e.preventDefault();
			if (e.repeat) return;
			held.set(e.code || e.key.toLowerCase(), button);
			game.heldButtons.add(button);
			game.sendButtons();
		} else if (e.key === "Escape" && expanded.peek()) {
			game.expanded.set(undefined);
			e.preventDefault();
		}
	});

	parent.event(document, "keyup", (e) => {
		if (!isActive()) return;

		const key = e.code || e.key.toLowerCase();
		const button = held.get(key);
		if (!button) return;
		e.preventDefault();
		held.delete(key);
		if ([...held.values()].includes(button)) return;
		game.heldButtons.delete(button);
		game.sendButtons();
	});

	parent.event(window, "blur", release);

	// An inactive card gets no key-up.
	parent.run((effect) => {
		if (!effect.get(game.active)) release();
	});
}

const arrows = new Map([
	["up", "↑"],
	["down", "↓"],
	["left", "←"],
	["right", "→"],
]);

/** The same live inputs preview a game on the grid and identify players while playing. */
function playerBar(parent: Effect, { game, expanded, players }: CardState): HTMLElement {
	const mode = DOM.create("span", { className: "boy__mode" });
	parent.run((effect) => {
		const { others, total } = effect.get(players);
		const playing = effect.get(expanded);
		mode.hidden = !playing && others === 0;
		mode.textContent = playing ? shared(effect.get(game.status) !== undefined, others) : `${total} playing`;
	});

	const inputs = DOM.create("div", { className: "boy__inputs" });
	const remote = parent.computed((effect) => effect.get(players).remote);
	parent.run((effect) => {
		const playing = effect.get(expanded);
		inputs.replaceChildren(
			...(effect.get(remote) ?? []).map((player) => {
				const held = player.buttons.map((button) => arrows.get(button) ?? button.toUpperCase()).join(" ");
				const row = DOM.create("span", { className: "boy__player", title: `Command route ${player.id}` });
				row.style.setProperty("--player", player.color);
				if (playing) row.append(DOM.create("span", { className: "boy__id" }, player.id));
				row.append(held);
				return row;
			}),
		);
	});

	return DOM.create(
		"div",
		{ className: "boy__players" },
		DOM.create(
			"div",
			{ className: "boy__heading" },
			DOM.create("span", { className: "boy__name" }, game.sessionId),
			mode,
		),
		inputs,
	);
}

function shared(reported: boolean, others: number): string {
	if (!reported) return "Shared controls";
	if (others === 0) return "Shared controls · Solo";
	return `Shared controls · +${others} other player${others === 1 ? "" : "s"}`;
}
