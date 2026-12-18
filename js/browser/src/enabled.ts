import { type Dispose, type Getter, Signal } from "@moq/signals";

/**
 * A custom element's own `connection.enabled`, which the page may also write. The page's writes set what
 * it wants and the element sets whether it can run (connected to a document, every attribute valid)
 * and whether the page lent it a connection; it reads as on only while the element runs on its own
 * connection and the page wants it. Kept apart, a page's disable survives the element suspending and
 * resuming, whenever the page writes it: an explicit page choice wins.
 */
export class Enabled extends Signal<boolean> {
	#wanted = true;
	#running = false;
	#lent: Getter<boolean> | undefined;
	#stopLent: Dispose | undefined;

	/** Whether the element runs: on its own connection while the page wants it, or on a lent one while that is enabled. */
	readonly live = new Signal(false);

	constructor() {
		super(false);
	}

	override set(value: boolean, force?: true): void {
		this.#wanted = value;
		this.#refresh(force);
	}

	run(running: boolean): void {
		this.#running = running;
		this.#refresh();
	}

	/** Put the gate on loan to a lent connection's `enabled`, observed without writing it, or end the loan with undefined. */
	borrow(enabled: Getter<boolean> | undefined): void {
		if (enabled === this.#lent) return;
		this.#stopLent?.();
		this.#lent = enabled;
		this.#stopLent = enabled?.subscribe(() => this.#refresh());
		this.#refresh();
	}

	/** Stop observing a lent connection's `enabled`. */
	close(): void {
		this.#stopLent?.();
		this.#stopLent = undefined;
	}

	#refresh(force?: true): void {
		super.set(this.#wanted && this.#running && !this.#lent, force);
		this.live.set(this.#running && (this.#lent ? this.#lent.peek() : this.#wanted));
	}
}
