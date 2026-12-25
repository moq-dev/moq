import { Derived, type Effect, type Getter, Signal } from "@moq/signals";
import type { Game } from "../game.ts";
import { players } from "../players.ts";

/** What one card's components share. */
export interface CardState {
	/** The game the card shows. */
	game: Game;
	/** Whether this game is the expanded one. */
	expanded: Getter<boolean>;
	/** Who is playing, and the buttons each holds. */
	players: Getter<ReturnType<typeof players>>;
}

/** Derive a card's shared state from its game. */
export function cardState(parent: Effect, game: Game): CardState {
	// Leaving a hovered card withdraws the command route before the server reports the release.
	let lastViewerId = game.viewerId.peek();
	const current = new Signal(players(game.status.peek(), lastViewerId, game.localButtons.peek()));

	parent.run((effect) => {
		lastViewerId = effect.get(game.viewerId) ?? lastViewerId;
		current.set(
			players(effect.get(game.status), lastViewerId, effect.get(game.localButtons), current.peek().localIds),
		);
	});

	return {
		game,
		expanded: new Derived([game.expanded], (id) => id === game.sessionId),
		players: current,
	};
}
