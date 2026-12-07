import type { Effect } from "@moq/signals";
import { formatMillis } from "@moq/ui";
import type MoqWatch from "../../element.ts";
import type { UiState } from "../state.ts";

type Variant = "live" | "loading" | "connecting" | "error";

function deriveStatus(
	url: URL | undefined,
	connection: "connecting" | "connected" | "disconnected",
	broadcast: "connecting" | "offline" | "loading" | "live" | "error" | "unsupported",
): { variant: Variant; text: string } {
	if (!url) return { variant: "error", text: "No URL" };
	if (connection === "disconnected") return { variant: "error", text: "Disconnected" };
	// Connected but still hearing the relay's announcements reads the same to a viewer.
	if (connection === "connecting" || broadcast === "connecting") return { variant: "connecting", text: "Connecting" };
	if (broadcast === "offline") return { variant: "error", text: "Offline" };
	if (broadcast === "error") return { variant: "error", text: "Refused" };
	if (broadcast === "unsupported") return { variant: "error", text: "Update player" };
	if (broadcast === "loading") return { variant: "loading", text: "Loading" };
	if (broadcast === "live") return { variant: "live", text: "Live" };
	return { variant: "loading", text: "Connected" };
}

/**
 * Compact status pill. Shows a pulsing dot + LIVE when streaming, plus the
 * current buffer latency. Clicking jumps to the Latency tab.
 */
export function liveBadge(parent: Effect, watch: MoqWatch, state: UiState): HTMLElement {
	const button = document.createElement("button");
	button.type = "button";
	button.className = "badge flex-align-center";
	button.title = "Latency settings";

	const dot = document.createElement("span");
	dot.className = "badge-dot";
	const text = document.createElement("span");
	text.className = "badge-text";
	const latency = document.createElement("span");
	latency.className = "badge-latency";

	button.append(dot, text, latency);

	parent.run((effect) => {
		const url = effect.get(watch.connection.url);
		const conn = effect.get(watch.connection.status);
		const broadcast = effect.get(watch.broadcast.out.status);
		const { variant, text: label } = deriveStatus(url, conn, broadcast);

		// The center overlay already explains an offline, refused, or unsupported broadcast;
		// don't duplicate it in the bar.
		button.style.display =
			broadcast === "offline" || broadcast === "error" || broadcast === "unsupported" ? "none" : "";
		button.dataset.variant = variant;
		text.textContent = label.toUpperCase();
	});

	parent.run((effect) => {
		// Show the total added latency (jitter buffer + codec frame overhead),
		// which is what the viewer actually experiences.
		const total = effect.get(watch.sync.out.delay);
		latency.textContent = `+${formatMillis(total.asMillis())} latency`;
	});

	parent.event(button, "click", () => {
		state.tab.set("latency");
		state.panel.set(true);
	});

	return button;
}
