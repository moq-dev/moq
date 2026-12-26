# `@moq/hang` `Health`

```ts
import { Duration } from "@moq/clock";
import { Identity } from "@moq/net";
import { Path } from "@moq/net";

export namespace Health {
	export interface Connection {
		bitrate?: number;
		evidence: Health.Evidence[];
		lostBytes?: number;
		lostPackets?: number;
		span?: Duration;
		stale?: true;
		verdict: Health.Verdict;
	}
	export interface Evidence {
		input: Health.Input;
		value?: number;
		verdict: Health.Verdict;
	}
	export interface Health {
		interval?: Duration;
		observer: Health.Observer;
		renditions: Record<string, Health.Rendition>;
		reset?: Health.Reset;
		role: Health.Role;
		stale?: true;
		transport: Health.Connection;
		verdict: Health.Verdict;
	}
	export type Input = "errors" | "headroom" | "late" | "loss" | "rtt" | "skipped" | "stalled";
	export interface Limits<T = number> {
		degraded: T;
		unhealthy: T;
	}
	export interface Observer {
		identity?: Identity.Valid;
		path: Path.Valid;
	}
	export interface PublisherThresholds {
		skipped: Health.Limits;
	}
	export interface Rendition {
		bitrate?: number;
		bytes?: number;
		evidence: Health.Evidence[];
		frames?: number;
		verdict: Health.Verdict;
	}
	export interface Report<S> {
		observer: Health.Observer;
		snapshot: S;
	}
	export type Reset = "decrease" | "replaced";
	export type Role = "publisher" | "viewer";
	export interface Sample<S> {
		age: Duration;
		current: Health.Report<S>;
		interval: Duration;
		previous?: Health.Report<S>;
	}
	export interface Thresholds {
		publisher: Health.PublisherThresholds;
		stale: Duration;
		transport: Health.TransportThresholds;
		viewer: Health.ViewerThresholds;
	}
	export interface TransportThresholds {
		headroom: Health.Limits;
		loss: Health.Limits;
		rtt: Health.Limits<Duration>;
	}
	export type Verdict = "degraded" | "healthy" | "unhealthy" | "unknown";
	export interface ViewerThresholds {
		errors: Health.Limits;
		late: Health.Limits;
		stalled: Health.Limits;
	}
	export function defaultThresholds(): Health.Thresholds;
	export function publisher(sample: Health.Sample<Stats.Snapshot>, thresholds?: Health.Thresholds): Health.Health;
	export function toJSON(health: Health.Health): unknown;
	export function viewer(sample: Health.Sample<Echo.Snapshot>, thresholds?: Health.Thresholds): Health.Health;
	export function withUptime<S extends {
		transport?: Stats.Transport;
	}>(sample: Health.Sample<S>, previous: Health.Report<S>): Health.Sample<S>;
}
```
