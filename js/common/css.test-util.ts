/**
 * The value a stylesheet's flat rules leave `property` with for exactly `selector`: the last one wins,
 * as in the cascade at equal specificity. Rules inside at-rules such as `@supports` count too.
 */
export function declared(css: string, selector: string, property: string): string | undefined {
	let value: string | undefined;
	for (const [, selectors, body] of css.replace(/\/\*[\s\S]*?\*\//g, "").matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
		if (!selectors.split(",").some((each) => each.trim() === selector)) continue;
		for (const declaration of body.split(";")) {
			const colon = declaration.indexOf(":");
			if (declaration.slice(0, colon).trim() === property) value = declaration.slice(colon + 1).trim();
		}
	}
	return value;
}
