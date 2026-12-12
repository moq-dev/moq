# `@moq/publish/support/element`

```ts
import { Level } from "@moq/publish/support";

export interface Report {
	rows: [group: string, feature: string, status: Status][];
	summary: Level;
}

export type Show = "always" | "error" | "never" | "warning";

export type Status = Level | boolean | undefined | {
	hardware?: boolean;
	software: boolean;
};

export abstract class Support extends HTMLElement {
	constructor();
	attributeChangedCallback(name: "details" | "show", _oldValue: null | string, newValue: null | string): void;
	connectedCallback(): void;
	get details(): boolean;
	set details(details: boolean);
	protected abstract detect(): Promise<Report>;
	disconnectedCallback(): void;
	static observedAttributes: readonly ["show", "details"];
	get show(): Show;
	set show(show: Show);
}

export default class extends Support {
	protected detect(): Promise<Report>;
}
```
