/** What the viewer is doing with a watch tile. */
export type Tile = {
	/** Whether the tile is on screen. */
	visible: boolean;
	/** Whether the broadcast offers a still this browser decodes, or undefined until its catalog arrives. */
	thumbnail: boolean | undefined;
	/** Whether the viewer is engaging the tile; see {@link engaged}. */
	engaged: boolean;
	/** Whether the viewer chose this tile for its sound and stats. */
	active: boolean;
};

/** Whether a tile holds its connection, plays video, and reads a fresh still to show instead. */
export type Preview = { connect: boolean; play: boolean; read: boolean };

/**
 * An offscreen tile holds no connection, so no catalog, still, video, or audio, unless it is the
 * active one, which keeps its sound and stats. A visible tile plays video only while engaged and otherwise
 * shows its latest still, read again each time it comes on screen or is let go. Nothing plays until
 * the catalog says whether a still exists. A broadcast without one plays while visible, as before.
 */
export function preview(tile: Tile): Preview {
	if (!tile.visible) return { connect: tile.active, play: false, read: false };
	if (tile.thumbnail === undefined) return { connect: true, play: false, read: false };
	const play = !tile.thumbnail || tile.engaged;
	return { connect: true, play, read: !play };
}

/** The one tile that plays sound, and whether a touch chose it. */
export type Activation = { name: string; touch: boolean };

/** What the viewer's pointer and keyboard are doing with a tile. */
export type Viewer = { hovered: boolean; focused: boolean; active: Activation | undefined };

/**
 * A tile plays video while hovered or keyboard-focused. Activating it for sound does not engage it,
 * except by a touch, which has no hover: the tapped tile plays until another activation replaces it.
 */
export function engaged(name: string, viewer: Viewer): boolean {
	return viewer.hovered || viewer.focused || (viewer.active?.name === name && viewer.active.touch);
}

/** The activation after a tile is unmuted: unmuting any tile other than the active one activates it. */
export function unmuted(name: string, active: Activation | undefined): Activation {
	return active?.name === name ? active : { name, touch: false };
}
