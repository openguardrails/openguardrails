/**
 * Upstream features whose backend is not ported to the OpenGuardrails gateway yet. The code stays, so upstream UI
 * merges apply, but nothing offers them. Remove an entry when its API ships. Pages are listed in navItems.tsx,
 * providers in logs.ts (HiddenProviders).
 */

/** MCP client auth types the gateway does not accept. */
const MCP_AUTH_TYPES: ReadonlySet<string> = new Set(["aws_sigv4"]);

export const isMCPAuthTypePorted = (authType: string): boolean => !MCP_AUTH_TYPES.has(authType);

/** Signing a client assertion with a private key (private_key_jwt) at an upstream token endpoint. */
export const MCP_CLIENT_ASSERTION_PORTED = false;

/** Relay async jobs (`routes[].job`): the gateway drops the setting. */
export const RELAY_JOBS_PORTED = false;
