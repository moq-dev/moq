import { ProtocolViolation, sessionClosed } from "../error.ts";
import { Cost, type Hop, randomHop } from "../hop.ts";
import type { Reader } from "../stream.ts";
import { activeCountFromSetup, activeCountIntoSetup } from "./active_count.ts";
import * as Cluster from "./cluster.ts";
import { IetfSessionCode } from "./error.ts";
import { hiddenFromSetup, hiddenIntoSetup } from "./hidden.ts";
import { Setup } from "./setup.ts";
import { implementationFromSetup, implementationIntoSetup, SetupOption, SetupOptions } from "./setup_options.ts";
import { solicitFromSetup, solicitIntoSetup } from "./solicit.ts";
import { TOKEN_OUT_OF_BAND, type Token, tokenFromSetup, tokenIntoSetup } from "./token.ts";
import type { IetfVersion } from "./version.ts";

/**
 * What the peer's moq-transport SETUP declared, resolved once its Setup Stream is read.
 * Mirrors `peer::Peer` in `rs/moq-net`.
 *
 * @internal
 */
export interface PeerSetup {
	/** Whether the peer asked to be solicited before unsolicited PUBLISH_NAMESPACE (MoQ Solicit). */
	solicit?: boolean;
	/** Whether the peer understands the HIDDEN parameter (MoQ Hidden). */
	hidden: boolean;
	/** Whether both SETUPs declared MoQ Active Count. */
	activeCount: boolean;
	/** The Hop IDs settled by SETUP (MoQ Cluster). */
	cluster?: Cluster.Hops;
	/** What crossing this link costs: our own price, else the peer's RELAY_COST, else the default link cost. */
	linkCost: Cost;
	/** The implementation the peer advertised in SETUP, if any. */
	peerImplementation?: string;
}

/**
 * Build our outgoing moq-transport SETUP message and the session's own Hop ID.
 *
 * @internal
 */
export function buildSetup(
	implementation: string,
	{
		client,
		token,
		cost,
		self = randomHop(),
	}: {
		client: boolean;
		token?: string | Token;
		/** Our price for this link, declared as RELAY_COST and winning over the peer's. */
		cost?: Cost;
		self?: Hop;
	},
): { self: Hop; msg: Setup } {
	const params = new SetupOptions();
	implementationIntoSetup(params, implementation);
	solicitIntoSetup(params);
	hiddenIntoSetup(params);
	activeCountIntoSetup(params);
	// Only a client presents a connection credential.
	if (client && token !== undefined) {
		tokenIntoSetup(
			params,
			typeof token === "string" ? { kind: TOKEN_OUT_OF_BAND, value: new TextEncoder().encode(token) } : token,
		);
	}
	Cluster.intoSetup(params, self);
	if (cost !== undefined) params.setVarint(SetupOption.RelayCost, cost);
	return { self, msg: new Setup({ parameters: params }) };
}

/**
 * Decode and validate a peer's moq-transport SETUP off its uni stream (after its stream type
 * varint has been consumed).
 *
 * @internal
 */
export async function decodePeerSetup(
	reader: Reader,
	version: IetfVersion,
	client: boolean,
	self: Hop,
	cost?: Cost,
): Promise<PeerSetup> {
	const setup = await Setup.decode(reader, version).catch((err: unknown) => {
		if (err instanceof ProtocolViolation || sessionClosed(err)) throw err;
		throw new ProtocolViolation("invalid SETUP", { cause: err });
	});
	// Option types and varint values, but only lengths for byte options: no credential.
	const vars = [...setup.parameters.vars].map(([kind, value]) => `0x${kind.toString(16)}=${value}`);
	const bytes = [...setup.parameters.bytes].map(([kind, value]) => `0x${kind.toString(16)}:${value.length}B`);
	console.debug(`peer SETUP options: vars=[${vars.join(", ")}] bytes=[${bytes.join(", ")}]`);

	// A server sends neither PATH nor AUTHORITY (draft-22 sections 9.1.1 and 9.1.2).
	if (client && setup.parameters.getBytes(SetupOption.Path) !== undefined) {
		throw new ProtocolViolation("server SETUP carries PATH", { code: IetfSessionCode.InvalidPath });
	}
	if (client && setup.parameters.getBytes(SetupOption.Authority) !== undefined) {
		throw new ProtocolViolation("server SETUP carries AUTHORITY", { code: IetfSessionCode.InvalidAuthority });
	}
	// Nothing here uses the peer's token, but one that cannot be decoded still closes the
	// session (draft-22 section 8.9).
	tokenFromSetup(setup.parameters);

	return {
		solicit: solicitFromSetup(setup.parameters),
		hidden: hiddenFromSetup(setup.parameters),
		activeCount: activeCountFromSetup(setup.parameters),
		cluster: { self, peer: Cluster.fromSetup(setup.parameters) },
		peerImplementation: implementationFromSetup(setup.parameters),
		// RELAY_COST is directional: the peer's prices what we pull from it, unless we priced it.
		linkCost: cost ?? setup.parameters.getVarint(SetupOption.RelayCost) ?? Cost.link,
	};
}
