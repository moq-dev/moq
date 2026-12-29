import { type ConnectProps, connect as connectSession } from "./connect.ts";

// Distribute Omit over each branch so a test cannot combine incompatible options.
export type Options<T = ConnectProps> = T extends unknown ? Omit<T, "url"> : never;

export function connect(url: URL, props: Options = {}) {
	return connectSession({ url, ...props });
}
