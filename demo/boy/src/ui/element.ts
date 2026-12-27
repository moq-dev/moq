import * as DOM from "@moq/browser/ui/dom";
import { Effect } from "@moq/signals";
import type MoqBoy from "../element.ts";
import { grid } from "./components/grid.ts";
import styles from "./styles/index.css?inline";

/** Render the UI for `boy` into `root`, returning the function that removes it. */
export function mount(boy: MoqBoy, root: ShadowRoot): () => void {
	const effect = new Effect();
	DOM.render(effect, root, [DOM.create("style", {}, styles), grid(effect, boy)]);
	return () => effect.close();
}
