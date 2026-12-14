import { EdgeDevice } from "@/lib/types/edge";

export interface DeviceFilters {
	os: string[];
	app: string[];
	mcp: string[];
	appStatus: string[];
	mcpStatus: string[];
}

export const NO_FILTERS: DeviceFilters = { os: [], app: [], mcp: [], appStatus: [], mcpStatus: [] };

const any = (wanted: string[], have: string[]) => wanted.length === 0 || wanted.some((w) => have.includes(w));

/** Within a section any ticked value matches; sections narrow each other. */
export function filterDevices(devices: EdgeDevice[], f: DeviceFilters, search: string): EdgeDevice[] {
	const q = search.trim().toLowerCase();
	return devices.filter(
		(d) =>
			(q === "" || [d.hostname, d.hardware_id, d.owner ?? ""].some((s) => s.toLowerCase().includes(q))) &&
			any(f.os, [d.platform]) &&
			any(
				f.app,
				d.apps.map((a) => a.key),
			) &&
			any(
				f.mcp,
				d.mcp_servers.map((m) => m.key),
			) &&
			any(
				f.appStatus,
				d.apps.map((a) => a.status),
			) &&
			any(
				f.mcpStatus,
				d.mcp_servers.map((m) => m.status),
			),
	);
}

/** Where the agent reads its managed configuration, per platform. */
export const MANAGED_CONFIG_PATHS = [
	{ os: "macOS", path: "/Library/Application Support/OpenGuardrails Edge/config.json" }, // i18n-ignore: file path
	{ os: "Linux", path: "/etc/openguardrails-edge/config.json" }, // i18n-ignore: file path
];

/** Enroll one device by hand. */
export function enrollCommand(gateway: string, token: string): string {
	return `sudo ogr-edge enroll --gateway ${gateway} --token ${token}`;
}

/** The managed config.json an MDM deploys: the device enrolls on its own. */
export function managedConfig(gateway: string, token: string): string {
	return JSON.stringify({ base_url: gateway, enrollment_token: token }, null, 2);
}
