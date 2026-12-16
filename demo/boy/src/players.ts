import type { GameStatus } from "./schemas.ts";

// Keep the hue away from the local olive accent, with light colors on dark chips.
function color(id: string) {
	let hash = 0;
	for (let i = 0; i < id.length; i++) hash = (Math.imul(hash, 31) + id.charCodeAt(i)) >>> 0;
	return `hsl(${165 + ((Math.imul(hash, 137) >>> 0) % 210)} 95% 74%)`;
}

/** Split immediate local input from server-reported remote holds. */
export function players(
	status: GameStatus | undefined,
	viewerId: string | undefined,
	heldButtons: readonly string[],
	previous?: ReadonlySet<string>,
) {
	// A new route can open before status drops the old one. Retain only routes still
	// visible in latency (which includes idle players), plus the latest local route.
	const ids = Object.keys(status?.latency ?? {});
	const localIds = new Set(ids.filter((id) => previous?.has(id)));
	if (viewerId !== undefined) localIds.add(viewerId);
	const others = ids.filter((id) => !localIds.has(id)).length;
	const remote = Object.entries(status?.inputs ?? {})
		.filter(([id, buttons]) => !localIds.has(id) && buttons.length > 0)
		.map(([id, buttons]) => ({ id, color: color(id), buttons }));

	return {
		localIds,
		total: others + Number(ids.length > others),
		others,
		remote,
		button: (name: string) => ({
			selfPressed: heldButtons.includes(name),
			otherPlayers: remote.filter((player) => player.buttons.includes(name)),
			// A legacy union can include our own delayed key-up, even with other players present.
			combined: others > 0 && status?.inputs === undefined && !!status?.buttons.includes(name),
		}),
	};
}
