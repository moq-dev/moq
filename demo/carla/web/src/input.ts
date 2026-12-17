import type { DriveState, Gear } from "./schemas.ts";

/** The truck's safe resting state. */
export const REST: DriveState = { steering: 0, throttle: 0, brake: 1, gear: "neutral" };

/** Initial manual handoff: keep steering and gear, coast with both pedals released. */
export function takeoverState(measured: DriveState | undefined): DriveState {
	return { steering: measured?.steering ?? 0, gear: measured?.gear ?? "forward", throttle: 0, brake: 0 };
}

/** A gear change requires some brake and a released throttle. */
const SHIFT_MAX_THROTTLE = 0.01;

/** Require braking before using a wheel paddle. */
export function canShift(state: Pick<DriveState, "throttle" | "brake">): boolean {
	return state.brake > 0 && state.throttle <= SHIFT_MAX_THROTTLE;
}

/** Move `current` toward `target` by at most `step`, without overshooting. */
export function moveToward(current: number, target: number, step: number): number {
	if (Math.abs(target - current) <= step) return target;
	return current + Math.sign(target - current) * step;
}

/** Integrate held drive keys over dt seconds, braking before reversing measured motion. */
export function applyKeys(
	current: DriveState,
	held: ReadonlySet<string>,
	dt: number,
	telemetry?: { speed?: number; gear?: Gear },
): DriveState {
	const left = held.has("a") || held.has("arrowleft");
	const right = held.has("d") || held.has("arrowright");
	const turn = Number(right) - Number(left);
	const steering = moveToward(current.steering, turn, (turn ? 2.4 : 3) * dt);

	const forward = held.has("w") || held.has("arrowup");
	const reverse = held.has("s") || held.has("arrowdown");
	const moving = telemetry?.gear ?? current.gear;
	const opposing = (forward && moving === "reverse") || (reverse && moving === "forward");
	if (held.has(" ") || (forward && reverse) || (opposing && (telemetry?.speed ?? 0) > 0.5)) {
		return { steering, gear: current.gear, throttle: 0, brake: moveToward(current.brake, 1, 6 * dt) };
	}
	if (forward || reverse) {
		const gear = forward ? "forward" : "reverse";
		const throttle = current.gear === gear ? current.throttle : 0;
		return { steering, gear, throttle: moveToward(throttle, 1, 2.5 * dt), brake: 0 };
	}
	return {
		steering,
		gear: current.gear,
		throttle: moveToward(current.throttle, 0, 2.5 * dt),
		brake: moveToward(current.brake, 0, 6 * dt),
	};
}

/** A steady wheel or pedal still counts as input, even without motion between frames. */
export function hasInput(keys: ReadonlySet<string>, wheel?: Omit<DriveState, "gear">): boolean {
	return keys.size > 0 || (!!wheel && (wheel.steering !== 0 || wheel.throttle > 0 || wheel.brake > 0));
}

/** Return whether an analog state differs enough to publish. */
export function changed(current: DriveState, next: Pick<DriveState, "steering" | "throttle" | "brake">): boolean {
	const epsilon = 0.01;
	return (
		Math.abs(current.steering - next.steering) > epsilon ||
		Math.abs(current.throttle - next.throttle) > epsilon ||
		Math.abs(current.brake - next.brake) > epsilon
	);
}
