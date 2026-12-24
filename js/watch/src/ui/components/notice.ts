import type { Effect } from "@moq/signals";

/** What a center notice says, and what its Retry button does if it offers one. */
export interface Notice {
	text: string;
	retry?: () => void;
}

/** A centered notice styled by `notice.css`, following `read` and hidden while that returns undefined. */
export function notice(parent: Effect, read: (effect: Effect) => Notice | undefined): HTMLElement {
	const container = document.createElement("div");
	container.className = "watch-ui__notice";
	container.setAttribute("role", "status");
	container.setAttribute("aria-live", "polite");

	const text = document.createElement("span");
	text.className = "watch-ui__notice-text";
	container.appendChild(text);

	const button = document.createElement("button");
	button.type = "button";
	button.className = "chip";
	button.textContent = "Retry";
	container.appendChild(button);

	parent.run((effect) => {
		const shown = read(effect);
		const retry = shown?.retry;
		if (shown) text.textContent = shown.text;
		button.style.display = retry ? "" : "none";
		container.style.display = shown ? "" : "none";
		if (retry) effect.event(button, "click", () => retry());
	});

	return container;
}
