import * as z from "zod/mini";

// A missing counter reads as zero, so a newer relay can add counters and an older one can omit them.
const count = z.number().check(z.nonnegative(), z.refine(Number.isInteger));
const counter = z._default(count, 0);
// A missing nested object reads as all zeros. Every field defaults, so `{}` is a valid input,
// which the generic shape cannot show the type checker.
const zeros = <S extends z.core.$ZodLooseShape>(shape: S) => z.prefault(z.object(shape), {} as never);

const content = { bytes: counter, frames: counter, groups: counter };

/** Payload a subscriber skipped for falling behind its delay budget. */
export const ContentSchema = zeros(content);

const histogram = {
	"50ms": counter,
	"100ms": counter,
	"250ms": counter,
	"500ms": counter,
	"1s": counter,
	"2s": counter,
	"5s": counter,
	inf: counter,
};

/** Bytes by a sampled media-time value, one bucket per upper edge, the last open above `5s`. */
export const HistogramSchema = zeros(histogram);

/** Cumulative traffic counters for one slice of a node's traffic; a live count is `*_started - *_ended`. */
export const TrafficSchema = zeros({
	announces_started: counter,
	announces_ended: counter,
	announced_bytes: counter,
	broadcasts_started: counter,
	broadcasts_ended: counter,
	subscriptions_started: counter,
	subscriptions_ended: counter,
	fetches: counter,
	bytes: counter,
	frames: counter,
	groups: counter,
	datagrams: counter,
	inflated: counter,
	stale: ContentSchema,
	// Only senders that see peer ACKs can report viewer lag and undelivered payload.
	lag: z.optional(z.object(histogram)),
	dropped: z.optional(z.object({ ...content, datagrams: counter })),
	// Ingress only: live timed frames' bytes by how late they arrived against their track's
	// pace, frames below the newest timestamp of the group before theirs, and the
	// publisher's pauses over a second.
	drift: HistogramSchema,
	timestamp_regressions: counter,
	stalls: counter,
});

/** Sessions refused before admission, by reason. */
export const RefusalsSchema = zeros({
	refused: counter,
	unavailable: counter,
	request: counter,
	forbidden: counter,
	membership: counter,
	expired: counter,
	limit: counter,
});

/** Admitted sessions that ended abnormally, by kind. */
export const FailuresSchema = zeros({
	idle_timeout: counter,
	transport: counter,
	application: counter,
	expired: counter,
	protocol_violation: counter,
	unauthorized: counter,
	too_many_requests: counter,
});

/** Route withdrawals by kind. */
export const WithdrawalsSchema = zeros({ dead: counter, drain: counter });

/** Routes and claims a peer forwarded that a relay refused, keeping the session, by reason. */
export const RouteRefusalsSchema = zeros({ path: counter, scope: counter, looped: counter });

/** Sessions closed for their route layer, by kind. */
export const RouteClosesSchema = zeros({
	stalled: counter,
	overrun: counter,
	malformed: counter,
	role: counter,
	unasked: counter,
	other: counter,
});

/** What one label's moq-lite-07 sessions did on the route layer. */
export const RoutesSchema = zeros({
	changed: counter,
	rewritten: counter,
	sent: WithdrawalsSchema,
	received: WithdrawalsSchema,
	refused: RouteRefusalsSchema,
	closed: RouteClosesSchema,
});

/** Sessions and requests under one stats label; live sessions are `sessions_started - sessions_ended`. */
export const PresenceSchema = zeros({
	sessions_refused: RefusalsSchema,
	sessions_failed: FailuresSchema,
	requests: counter,
	sessions_started: counter,
	sessions_ended: counter,
	// Connected sessions with at least one accepted subscription. Older nodes omit this gauge.
	subscribers: z.optional(count),
	sent_bytes: counter,
	received_bytes: counter,
	// Payload sent counted once it first went out, acknowledged or not. Absent, not zero, when a node
	// behind the readout predates it. Overhead is the `wire_tx` delta minus this delta between two
	// readouts that both carry it, never the difference of the absolute values.
	transmitted_bytes: z.optional(count),
	announces_peak: counter,
	subscriptions_peak: counter,
	tracks_peak: counter,
	wire_tx: counter,
	wire_rx: counter,
	wire_lost: counter,
	credit_stalls: counter,
	credit_stalled_us: counter,
	credit_held_readers_us: counter,
	credit_held_evicted_us: counter,
	cwnd_blocked_us: counter,
	pacing_blocked_us: counter,
	routes: RoutesSchema,
});

/** One tier's cumulative counters for a whole node: egress, ingress, and sessions. */
export const TotalsSchema = zeros({ publisher: TrafficSchema, subscriber: TrafficSchema, sessions: PresenceSchema });

/**
 * When each side of a bucket's path began holding it announced, in Unix milliseconds; a side that
 * holds none is absent.
 */
export const AnnouncedSchema = zeros({ publisher: z.optional(z.number()), subscriber: z.optional(z.number()) });

/** Egress and ingress for one part of a prefix or one broadcast path, and since when a path is announced. */
export const UsageSchema = zeros({
	publisher: TrafficSchema,
	subscriber: TrafficSchema,
	// Older stats frames omit this live gauge. Producers sort, deduplicate, and cap it per path.
	publishers: z.optional(z.array(z.string())),
	announced: AnnouncedSchema,
});

/** One tier's counters for a broadcast prefix: its rollup, the broadcast at exactly it, and each direct child. */
export const PrefixSchema = zeros({
	publisher: TrafficSchema,
	subscriber: TrafficSchema,
	self: UsageSchema,
	children: z._default(z.record(z.string(), UsageSchema), {}),
});

/** One tier's counters for a bucket: its totals for the run, then live per-path traffic and per-label sessions. */
export const BucketSchema = zeros({
	publisher: TrafficSchema,
	subscriber: TrafficSchema,
	sessions: PresenceSchema,
	paths: z._default(z.record(z.string(), UsageSchema), {}),
	labels: z._default(z.record(z.string(), PresenceSchema), {}),
});

// Keyed by tier label, `""` for the default tier.
const tiers = <T extends z.ZodMiniType>(entry: T) => z.record(z.string(), entry);

/** A frame off the totals track, keyed by tier label. */
export const TotalsFrameSchema = tiers(TotalsSchema);
/** A frame off a presence track, keyed by tier label. */
export const PresenceFrameSchema = tiers(PresenceSchema);
/** A frame off a prefix track, keyed by tier label. */
export const PrefixFrameSchema = tiers(PrefixSchema);
/** A frame off a bucket track: the run's epoch and each tier's counters. */
export const BucketFrameSchema = z.object({
	epoch: z.string().check(
		z.minLength(1),
		z.refine((epoch) => !epoch.includes("/"), "an epoch holds no `/`"),
	),
	tiers: z._default(tiers(BucketSchema), {}),
});

/** Payload counters for skipped content. */
export type Content = z.infer<typeof ContentSchema>;
/** Cumulative traffic counters. */
export type Traffic = z.infer<typeof TrafficSchema>;
/** Session refusals by reason. */
export type Refusals = z.infer<typeof RefusalsSchema>;
/** Session failures by kind. */
export type Failures = z.infer<typeof FailuresSchema>;
/** Route withdrawals by kind. */
export type Withdrawals = z.infer<typeof WithdrawalsSchema>;
/** Refused routes and claims by reason. */
export type RouteRefusals = z.infer<typeof RouteRefusalsSchema>;
/** Sessions closed for their route layer, by kind. */
export type RouteCloses = z.infer<typeof RouteClosesSchema>;
/** What one label's moq-lite-07 sessions did on the route layer. */
export type Routes = z.infer<typeof RoutesSchema>;
/** Sessions and requests under one stats label. */
export type Presence = z.infer<typeof PresenceSchema>;
/** One tier's node-wide totals. */
export type Totals = z.infer<typeof TotalsSchema>;
/** When each side of a path began holding it announced. */
export type Announced = z.infer<typeof AnnouncedSchema>;
/** Egress and ingress for one path or prefix part. */
export type Usage = z.infer<typeof UsageSchema>;
/** One tier's counters for a broadcast prefix. */
export type Prefix = z.infer<typeof PrefixSchema>;
/** One tier's counters for a bucket. */
export type Bucket = z.infer<typeof BucketSchema>;
/** A frame off the totals track. */
export type TotalsFrame = z.infer<typeof TotalsFrameSchema>;
/** A frame off a presence track. */
export type PresenceFrame = z.infer<typeof PresenceFrameSchema>;
/** A frame off a prefix track. */
export type PrefixFrame = z.infer<typeof PrefixFrameSchema>;
/** A frame off a bucket track. */
export type BucketFrame = z.infer<typeof BucketFrameSchema>;

const endpoint = z.nullable(z.object({ path: z.string(), transport: z.string() }));

/** A refusal, abnormal end, or the interval's overflow by kind. Times are Unix milliseconds. */
export const OutcomeSchema = z.discriminatedUnion("type", [
	z.object({
		type: z.literal("refused"),
		at: count,
		endpoint,
		// Unknown reasons read as `refused`, so a newer relay can add one.
		reason: z.pipe(
			z.string(),
			z.catch(
				z.enum(["refused", "unavailable", "request", "forbidden", "membership", "expired", "limit"]),
				"refused",
			),
		),
	}),
	z.object({
		type: z.literal("failed"),
		at: count,
		endpoint,
		duration_ms: count,
		// Unknown reasons read as `application`, so a newer relay can add one.
		reason: z.pipe(
			z.string(),
			z.catch(
				z.enum([
					"idle_timeout",
					"transport",
					"application",
					"expired",
					"protocol_violation",
					"unauthorized",
					"too_many_requests",
				]),
				"application",
			),
		),
	}),
	z.object({ type: z.literal("summary"), at: count, refused: RefusalsSchema, failed: FailuresSchema }),
]);

/** A record on a label's outcomes track. */
export type Outcome = z.infer<typeof OutcomeSchema>;
