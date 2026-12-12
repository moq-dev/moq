/**
 * Validates a decoded or outgoing value, returning it typed or throwing. A zod schema fits as is,
 * as does any validator with this `parse` shape.
 */
export interface Schema<T> {
	/** Return `value` as a `T`, or throw if it is not one. */
	parse(value: unknown): T;
}
