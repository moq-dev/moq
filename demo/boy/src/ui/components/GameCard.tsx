import { Signals } from "@moq/net";
import { createEffect, For, onCleanup, onMount, Show } from "solid-js";
import type { Game } from "../../game.ts";
import { KEY_MAP } from "../../game.ts";
import { GameUIContextProvider } from "../context";
import { useGameUI } from "../hooks/use-boy-ui";
import Controls from "./Controls";
import StatsPanel from "./StatsPanel";

export default function GameCard(props: { game: Game }) {
	return (
		<GameUIContextProvider game={props.game}>
			<GameCardInner />
		</GameUIContextProvider>
	);
}

function GameCardInner() {
	const ctx = useGameUI();
	const game = ctx.game;

	let canvasRef!: HTMLCanvasElement;
	const signals = new Signals.Effect();

	// Set canvas on the game once mounted; it wires it into the renderer.
	onMount(() => {
		game.canvas.set(canvasRef);
	});

	// Keyboard input - preventDefault when expanded or hovered.
	const isActive = () => game.expanded.peek() === game.sessionId || game.hovered.peek();

	const onKeyDown = (e: KeyboardEvent) => {
		if (!isActive()) return;

		const button = KEY_MAP[e.key];
		if (button) {
			e.preventDefault();
			if (e.repeat) return;
			game.heldButtons.add(button);
			game.sendButtons();
		} else if (e.key === "Escape" && ctx.expanded()) {
			game.expanded.set(undefined);
			e.preventDefault();
		}
	};

	const onKeyUp = (e: KeyboardEvent) => {
		if (!isActive()) return;
		const button = KEY_MAP[e.key];
		if (button) {
			game.heldButtons.delete(button);
			game.sendButtons();
			e.preventDefault();
		}
	};

	const onBlur = () => {
		if (game.heldButtons.size > 0) {
			game.heldButtons.clear();
			game.sendButtons();
		}
	};

	// Clear buttons when card becomes inactive.
	createEffect(() => {
		if (!ctx.active() && game.heldButtons.size > 0) {
			game.heldButtons.clear();
			game.sendButtons();
		}
	});

	// Register global keyboard listeners.
	signals.event(document, "keydown", onKeyDown);
	signals.event(document, "keyup", onKeyUp);
	signals.event(window, "blur", onBlur);

	onCleanup(() => signals.close());

	return (
		// biome-ignore lint/a11y/noStaticElementInteractions: mouse events for hover tracking, not interaction
		<div
			class="boy__card"
			classList={{ "boy__card--expanded": ctx.expanded() }}
			onMouseEnter={() => game.hovered.set(true)}
			onMouseLeave={() => game.hovered.set(false)}
		>
			<div class="boy__screen">
				<canvas
					ref={canvasRef}
					class="boy__video"
					tabIndex={0}
					onClick={() => game.expanded.set(game.sessionId)}
					onKeyDown={(e) => {
						if (e.key === " ") {
							e.preventDefault();
							e.stopPropagation();
							game.expanded.set(game.sessionId);
						}
					}}
				/>
				<PlayerBar />
			</div>
			<Show when={ctx.expanded()}>
				<div class="boy__panel boy__panel--left">
					<Controls />
				</div>
				<div class="boy__panel boy__panel--right">
					<StatsPanel />
				</div>
			</Show>
		</div>
	);
}

const arrows = new Map([
	["up", "↑"],
	["down", "↓"],
	["left", "←"],
	["right", "→"],
]);

/** The same live inputs preview a game on the grid and identify players while playing. */
function PlayerBar() {
	const ctx = useGameUI();
	const others = () => ctx.players().others;
	const shared = () => {
		if (!ctx.status()) return "Shared controls";
		if (others() === 0) return "Shared controls · Solo";
		return `Shared controls · +${others()} other player${others() === 1 ? "" : "s"}`;
	};

	return (
		<div class="boy__players">
			<div class="boy__heading">
				<span class="boy__name">{ctx.game.sessionId}</span>
				<Show when={ctx.expanded() || others() > 0}>
					<span class="boy__mode">{ctx.expanded() ? shared() : `${ctx.players().total} playing`}</span>
				</Show>
			</div>
			<div class="boy__inputs">
				<For each={ctx.players().remote}>
					{(player) => (
						<span
							class="boy__player"
							style={{ "--player": player.color }}
							title={`Command route ${player.id}`}
						>
							<Show when={ctx.expanded()}>
								<span class="boy__id">{player.id}</span>
							</Show>
							{player.buttons.map((button) => arrows.get(button) ?? button.toUpperCase()).join(" ")}
						</span>
					)}
				</For>
			</div>
		</div>
	);
}
