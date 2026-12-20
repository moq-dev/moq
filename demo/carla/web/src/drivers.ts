import type { DriverEntry, DriveState, TruckStatus } from "./schemas.ts";

/** Normalize the two worker formats at the status boundary, retaining the shift protocol. */
export function normalize(status: TruckStatus) {
	const drivers: Record<string, DriverEntry> =
		status.drivers ?? (status.driver ? { [status.driver]: { ...status.accepted, sequence: status.sequence } } : {});
	return { ...status, drivers, shared: status.drivers !== undefined };
}

// Spread adjacent choices across hues, with a slot for each of the worker's 16 drivers.
const COLORS = [
	"#ffb54c",
	"#ff80cb",
	"#a5ed62",
	"#be9aff",
	"#ff8066",
	"#49ebae",
	"#ffec70",
	"#e981ff",
	"#ff9661",
	"#8cef89",
	"#ff6a96",
	"#cffc62",
	"#a29bff",
	"#ffd287",
	"#66e3bd",
	"#ffacc3",
];

/** Resolve palette collisions in the worker’s join order, including the local driver. */
function colorFor(id: string, used: Set<string>): string {
	let hash = 0;
	for (const c of id) hash = (Math.imul(hash, 31) + c.charCodeAt(0)) >>> 0;
	let index = hash % COLORS.length;
	if (used.size < COLORS.length) {
		while (used.has(COLORS[index])) index = (index + 1) % COLORS.length;
	}
	used.add(COLORS[index]);
	return COLORS[index];
}

/** Remote requests use the same color on the road, pedals and input strip. */
export interface RemoteDriver {
	state: DriverEntry;
	color: string;
}

/** Separate the local echo from the requests to draw for other players. */
export function partition(drivers: Record<string, DriverEntry>, id?: string) {
	const others: RemoteDriver[] = [];
	const used = new Set<string>();
	let self: DriverEntry | undefined;
	for (const [name, state] of Object.entries(drivers)) {
		const color = colorFor(name, used);
		if (name === id) self = state;
		else others.push({ state, color });
	}
	return { self, others, count: others.length + Number(!!self) };
}

/** Describe analog requests in keyboard terms, including coasting in reverse. */
export function chips(state: DriveState): string[] {
	const inputs = [];
	if (state.throttle > 0) inputs.push(state.gear === "reverse" ? "S" : "W");
	if (state.steering !== 0) inputs.push(state.steering < 0 ? "A" : "D");
	if (state.brake > 0) inputs.push("BRAKE");
	if (state.gear === "reverse") inputs.push("REV");
	return inputs;
}
