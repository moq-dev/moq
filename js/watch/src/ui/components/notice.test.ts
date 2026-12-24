import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { Effect, Signal } from "@moq/signals";
import { fake, stubDocument } from "../dom.test-util.ts";
import { type Notice, notice } from "./notice.ts";

test("a notice shows its text, and a Retry button only with something to retry", async () => {
	using _document = stubDocument();
	const state = new Signal<Notice | undefined>(undefined);
	const effect = new Effect();
	try {
		const node = fake(notice(effect, (nested) => nested.get(state)));
		await yieldNow();
		expect(node.style.display).toBe("none");

		state.set({ text: "Nothing to do" });
		await yieldNow();
		expect(node.shown("span")?.textContent).toBe("Nothing to do");
		expect(node.shown("button")).toBeUndefined();

		// Each click runs the current action alone.
		const clicks: string[] = [];
		state.set({ text: "Failed", retry: () => clicks.push("first") });
		await yieldNow();
		expect(node.shown("span")?.textContent).toBe("Failed");
		expect(node.shown("button")?.textContent).toBe("Retry");
		node.shown("button")?.dispatchEvent(new Event("click"));
		expect(clicks).toEqual(["first"]);
		state.set({ text: "Failed", retry: () => clicks.push("second") });
		await yieldNow();
		node.shown("button")?.dispatchEvent(new Event("click"));
		expect(clicks).toEqual(["first", "second"]);

		state.set(undefined);
		await yieldNow();
		expect(node.style.display).toBe("none");
	} finally {
		effect.close();
	}
});
