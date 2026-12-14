import type { Signal } from "@moq/signals";

import type { Indicators } from "./indicators.ts";

export type Tab = "quality" | "captions" | "latency" | "stats";

/** Shared reactive UI chrome state, threaded through the control components. */
export interface UiState {
	indicators: Indicators;
	// Whether the overlay chrome (top + bottom bars) is currently shown.
	chrome: Signal<boolean>;
	// Whether the settings sheet is open.
	panel: Signal<boolean>;
	// The active settings tab.
	tab: Signal<Tab>;
}
