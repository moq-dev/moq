import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import { stubGlobals } from "@moq/common/test";
import { Effect } from "@moq/signals";
import { createFullscreen } from "./fullscreen.ts";

const NATIVE = ":fullscreen";
const WEBKIT = ":-webkit-full-screen";

// A page holding players that each sit in their own shadow root, as the overlays build them.
// `rooted` engines name the player on that root; `selectors` are the pseudo-classes they parse.
function browser(engine: { rooted: boolean; selectors: string[] }) {
	let current: object | undefined;
	const page = Object.assign(new EventTarget(), {
		// Retargeted: the page sees an element outside its own tree, whichever player is maximized.
		get fullscreenElement() {
			return current ? {} : null;
		},
		exitFullscreen: async () => show(undefined),
	});
	const show = (element: object | undefined) => {
		current = element;
		page.dispatchEvent(new Event("fullscreenchange"));
	};
	const player = () => {
		const element = {
			classList: { contains: (_name: string) => false },
			getRootNode: (): object =>
				engine.rooted ? { fullscreenElement: current === element ? element : null } : {},
			matches: (selector: string) => {
				if (!engine.selectors.includes(selector)) throw new DOMException("bad selector", "SyntaxError");
				return current === element;
			},
			requestFullscreen: async () => show(element),
		};
		return element as HTMLElement;
	};
	return { page, player, show };
}

for (const [name, engine] of Object.entries({
	"a shadow root that names it": { rooted: true, selectors: [] },
	":fullscreen alone": { rooted: false, selectors: [NATIVE] },
	"the webkit pseudo-class alone": { rooted: false, selectors: [WEBKIT] },
})) {
	test(`only the maximized player is active, found by ${name}`, async () => {
		const { page, player, show } = browser(engine);
		using _document = stubGlobals({ document: page });
		const effect = new Effect();
		try {
			const first = createFullscreen(effect, player());
			const second = createFullscreen(effect, player());
			const active = async () => {
				await yieldNow();
				return [first.active.peek(), second.active.peek()];
			};
			expect(await active()).toEqual([false, false]);

			second.toggle();
			expect(await active()).toEqual([false, true]);

			// The other player still enters rather than closing this one.
			first.toggle();
			expect(await active()).toEqual([true, false]);
			first.toggle();
			expect(await active()).toEqual([false, false]);

			// Something else on the page went fullscreen.
			show({});
			expect(await active()).toEqual([false, false]);
		} finally {
			effect.close();
		}
	});
}
