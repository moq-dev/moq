import { Signal } from "@moq/signals";
import * as Origin from "../origin.ts";
import { Connection } from "./pool.ts";

/**
 * A {@link Connection} standing in for a page-owned one already up, without dialing: it has no URL,
 * so the shared pool is never asked for a session whatever `enabled` says, and its `origin` holds a
 * table of its own from the start. Disposing closes the handle and that table.
 */
export class FakeConnection extends Connection implements Disposable {
	override readonly origin = new Signal<Origin.Producer | undefined>(new Origin.Producer());

	[Symbol.dispose](): void {
		this.close();
		this.origin.peek()?.close();
	}
}
