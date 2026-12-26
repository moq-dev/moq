import { expect, test } from "bun:test";
import { declared } from "@moq/common/css.test";

const css = await Bun.file(new URL("./styles/player.css", import.meta.url)).text();
const radius = (selector: string) => declared(css, selector, "border-radius");

test("a page's border-radius on <moq-publish-ui> reaches the player", () => {
	// An outer-page rule beats :host, and the player takes whatever the host ends up with.
	expect(radius(":host")).toBe("var(--spacing-8)");
	expect(radius(".player")).toBe("inherit");
});

test("fullscreen stays square whatever the page sets", () => {
	for (const selector of [".player:fullscreen", ".player:-webkit-full-screen", ".player--pseudo-fullscreen"]) {
		expect(radius(selector)).toBe("0");
	}
	// The pseudo-fullscreen class only ties .player's specificity, so it has to come later.
	expect(css.indexOf(".player--pseudo-fullscreen")).toBeGreaterThan(css.indexOf("border-radius: inherit"));
});
