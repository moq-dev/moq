import { createMemo, For, Show } from "solid-js";
import { useGameUI } from "../hooks/use-boy-ui";
import { createPair } from "../solid.ts";

/** All game controls: D-pad, A/B, Start/Select, Mute, Volume, Reset, Key hints. */
export default function Controls() {
	const ctx = useGameUI();
	const game = ctx.game;

	const [userMuted, setUserMuted] = createPair(game.userMuted);
	const [volume, setVolume] = createPair(game.volume);

	const toggleMute = (e: MouseEvent) => {
		e.stopPropagation();
		setUserMuted((prev) => !prev);
	};

	const onVolumeInput = (e: InputEvent) => {
		e.stopPropagation();
		const el = e.currentTarget as HTMLInputElement;
		setVolume(Number.parseFloat(el.value) / 100);
	};

	const onReset = (e: MouseEvent) => {
		e.stopPropagation();
		game.sendCommand({ type: "reset" });
	};

	const onBack = (e: MouseEvent) => {
		e.stopPropagation();
		game.expanded.set(undefined);
	};

	return (
		<div class="boy__controls">
			<button type="button" class="boy__back-btn" onClick={onBack}>
				<span aria-hidden="true">←</span> Back
			</button>
			<Dpad />
			<ABButtons />
			<MetaButtons />

			<div class="boy__volume">
				<span class="boy__volume-label">Vol {Math.round(volume() * 100)}</span>
				<input
					type="range"
					class="boy__volume-slider"
					aria-label="Volume"
					min="0"
					max="100"
					value={Math.round(volume() * 100)}
					onInput={onVolumeInput}
					onClick={(e) => e.stopPropagation()}
				/>
			</div>

			<div class="boy__util-buttons">
				<button
					type="button"
					class="boy__util-btn"
					classList={{ "boy__util-btn--unmuted": !userMuted() }}
					onClick={toggleMute}
				>
					{userMuted() ? "Unmute" : "Mute"}
				</button>
				<button type="button" class="boy__util-btn boy__util-btn--reset" onClick={onReset}>
					Reset
				</button>
			</div>

			<div class="boy__key-hints">
				<div>Arrows: D-pad</div>
				<div>Z: B &nbsp; X: A</div>
				<div>Enter: Start &nbsp; Shift: Select</div>
				<div>Esc: Back</div>
			</div>
		</div>
	);
}

/** D-pad: up, down, left, right arranged in a grid. */
function Dpad() {
	const buttons = [
		{ className: "boy__dpad-up", label: "\u25B2", name: "up" },
		{ className: "boy__dpad-left", label: "\u25C4", name: "left" },
		{ className: "boy__dpad-right", label: "\u25BA", name: "right" },
		{ className: "boy__dpad-down", label: "\u25BC", name: "down" },
	];

	return (
		<div class="boy__dpad">
			<For each={buttons}>
				{(btn) => <GameButton className={`boy__dpad-btn ${btn.className}`} label={btn.label} name={btn.name} />}
			</For>
		</div>
	);
}

/** A and B buttons. */
function ABButtons() {
	return (
		<div class="boy__ab-buttons">
			<GameButton className="boy__ab-btn" label="B" name="b" />
			<GameButton className="boy__ab-btn" label="A" name="a" />
		</div>
	);
}

/** Start and Select buttons. */
function MetaButtons() {
	return (
		<div class="boy__meta-buttons">
			<GameButton className="boy__meta-btn" label="Select" name="select" />
			<GameButton className="boy__meta-btn" label="Start" name="start" />
		</div>
	);
}

/** A local press fills the key. A remote press adds a ring and a count. */
function GameButton(props: { className: string; label: string; name: string }) {
	const ctx = useGameUI();
	const game = ctx.game;

	const input = createMemo(() => ctx.players().button(props.name));
	const others = () => input().otherPlayers;

	const onMouseDown = (e: MouseEvent) => {
		e.stopPropagation();
		game.heldButtons.add(props.name);
		game.sendButtons();
	};

	const onMouseUp = (e: MouseEvent) => {
		e.stopPropagation();
		game.heldButtons.delete(props.name);
		game.sendButtons();
	};

	const onMouseLeave = () => {
		if (game.heldButtons.has(props.name)) {
			game.heldButtons.delete(props.name);
			game.sendButtons();
		}
	};

	const onTouchStart = (e: TouchEvent) => {
		e.preventDefault();
		game.heldButtons.add(props.name);
		game.sendButtons();
	};

	const onTouchEnd = (e: TouchEvent) => {
		e.preventDefault();
		game.heldButtons.delete(props.name);
		game.sendButtons();
	};

	return (
		<button
			type="button"
			class={props.className}
			classList={{
				"boy__btn--active": input().selfPressed,
				"boy__btn--combined": input().combined && !input().selfPressed,
				"boy__btn--remote": others().length > 0,
			}}
			style={{ "--player": others()[0]?.color }}
			aria-label={props.name}
			aria-pressed={input().selfPressed}
			aria-description={
				others().length
					? `Held on command routes ${others()
							.map((p) => p.id)
							.join(", ")}`
					: undefined
			}
			data-button={props.name}
			onMouseDown={onMouseDown}
			onMouseUp={onMouseUp}
			onMouseLeave={onMouseLeave}
			onTouchStart={onTouchStart}
			onTouchEnd={onTouchEnd}
			onTouchCancel={onTouchEnd}
		>
			{props.label}
			<Show when={others().length}>
				<span class="boy__press-count">+{others().length}</span>
			</Show>
		</button>
	);
}
