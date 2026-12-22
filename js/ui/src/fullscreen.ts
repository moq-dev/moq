// Cross-browser fullscreen for the watch player and the publish preview.
//
// We fullscreen the shadow `.player` container (not the bare custom element) so the
// overlay chrome stays visible. Safari needs webkit-prefixed methods, and iPhone
// has no element fullscreen API at all: there we fall back to a CSS pseudo-fullscreen
// that pins the player to the viewport. The native iOS fullscreen API is only exposed
// on <video>, which we never render into.
import { type Effect, type Getter, Signal } from "@moq/signals";

type WebkitDocument = Document & {
	webkitExitFullscreen?: () => void;
};

type WebkitElement = HTMLElement & {
	webkitRequestFullscreen?: () => void;
};

const PSEUDO_CLASS = "player--pseudo-fullscreen";

/**
 * Whether `player` itself is maximized (real or pseudo fullscreen), rather than another element on
 * the page. `document.fullscreenElement` can't tell: inside a shadow tree it names the host.
 */
export function isFullscreen(player: HTMLElement): boolean {
	if (player.classList.contains(PSEUDO_CLASS)) return true;
	const root = player.getRootNode() as Document | ShadowRoot;
	if (root.fullscreenElement === player) return true;
	// Safari lacks `ShadowRoot.fullscreenElement`, but these match inside the shadow tree. `matches`
	// throws on a pseudo-class the engine can't parse, so each is tried separately.
	for (const selector of [":fullscreen", ":-webkit-full-screen"]) {
		try {
			if (player.matches(selector)) return true;
		} catch {
			// Unsupported selector on this engine.
		}
	}
	return false;
}

/** A fullscreen controller created by {@link createFullscreen}. */
export interface Fullscreen {
	/** Whether the player is currently maximized (real or pseudo fullscreen). */
	active: Getter<boolean>;
	/** Enter if windowed, exit if fullscreen. Must run inside a user gesture. */
	toggle(): void;
}

/**
 * Maximize `player`, falling back to the `player--pseudo-fullscreen` class where the browser
 * has no element fullscreen API or refuses the request. The overlay styles that class.
 *
 * @param parent Effect that owns the document listeners (auto-removed on cleanup).
 * @param player The shadow container to maximize.
 */
export function createFullscreen(parent: Effect, player: HTMLElement): Fullscreen {
	const doc = document as WebkitDocument;

	const active = new Signal(isFullscreen(player));
	const refresh = () => active.set(isFullscreen(player));

	// Real fullscreen changes (incl. Esc / browser chrome) refresh the state too.
	parent.event(document, "fullscreenchange", refresh);
	parent.event(document, "webkitfullscreenchange", refresh);

	const enterPseudo = () => {
		player.classList.add(PSEUDO_CLASS);
		refresh();
	};
	const exitPseudo = () => {
		player.classList.remove(PSEUDO_CLASS);
		refresh();
	};

	const enter = () => {
		const el = player as WebkitElement;
		if (el.requestFullscreen) {
			// Promise may reject (denied / not a user gesture): fall back gracefully.
			el.requestFullscreen().catch(() => enterPseudo());
			return;
		}
		if (el.webkitRequestFullscreen) {
			el.webkitRequestFullscreen();
			return;
		}

		// iPhone: no element fullscreen API, so pin the player to the viewport instead.
		enterPseudo();
	};

	const exit = () => {
		if (player.classList.contains(PSEUDO_CLASS)) {
			exitPseudo();
			return;
		}
		if (document.exitFullscreen) {
			document.exitFullscreen().catch(() => {});
			return;
		}
		doc.webkitExitFullscreen?.();
	};

	// Read the live state rather than the signal, whose writes land a microtask later.
	const toggle = () => (isFullscreen(player) ? exit() : enter());

	return { active, toggle };
}
