import * as DOM from "@moq/browser/ui/dom";
import type { Dispose, Effect } from "@moq/signals";
import type MoqBoy from "../../element.ts";
import type { Game } from "../../game.ts";
import { gameCard } from "./game-card.ts";

/** What the grid reads from the element. */
type GridSource = Pick<MoqBoy, "games" | "expanded"> & { connection: Pick<MoqBoy["connection"], "status"> };

/** Every discovered game, or why there is none. */
export function grid(parent: Effect, boy: GridSource): HTMLElement {
	const root = DOM.create("div", { className: "boy__grid" });

	parent.run((effect) => {
		root.classList.toggle("boy__grid--expanded", effect.get(boy.expanded) !== undefined);
	});

	parent.run((effect) => {
		const status = effect.get(boy.connection.status);
		if (effect.get(boy.games).size > 0 || status === "disconnected") return;

		const text = status === "connecting" ? "Connecting..." : "No games found";
		DOM.render(effect, root, DOM.create("div", { className: "boy__empty" }, DOM.create("span", {}, text)));
	});

	// A card lives as long as its game, so others coming and going never disturb its canvas or a held button.
	// The map keeps insertion order, so appending each new card matches it.
	const cards = new Map<Game, Dispose>();
	parent.run((effect) => {
		const games = new Set(effect.get(boy.games).values());

		for (const [game, dispose] of cards) {
			if (games.has(game)) continue;
			dispose();
			cards.delete(game);
		}

		for (const game of games) {
			if (cards.has(game)) continue;
			cards.set(
				game,
				parent.run((card) => DOM.render(card, root, gameCard(card, game))),
			);
		}
	});

	return root;
}
