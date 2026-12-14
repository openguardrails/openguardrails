import "@/lib/i18n";
import { renderToStaticMarkup } from "react-dom/server";
import { it, expect, vi } from "vitest";
import { PermissionSettings, PermissionApprovals } from "./permissionReview";
import { policyToForm, formToPolicy } from "../../guardrails/views/policySheet";

import { permissionDraft } from "./permissionPolicies";
import { SELECTABLE_DETECTORS, PERMISSION_POINTS } from "@/lib/types/guardrailPolicies";
it("keeps permission decisions out of the content picker and limits them to calls", () => {
	expect(SELECTABLE_DETECTORS).not.toContain("permissions");
	expect(SELECTABLE_DETECTORS).not.toContain("agent_action");
	expect(PERMISSION_POINTS).toEqual(["tool_call", "mcp_tool_call"]);
	expect(permissionDraft()).toMatchObject({ apply_to: ["tool_call"], detect: { type: "permissions" } });
	expect(permissionDraft().action).toBeUndefined();
});
const ticket = {
	id: "r1",
	remaining_ms: 1750,
	request: { policy: "remote", target: "mcp", session: "session-a", calls: [{ name: "upload", arguments: { path: "<private>" } }] },
};
let enabled = true;
vi.mock("@/lib/store/apis/guardrailsApi", async (importOriginal) => ({
	...(await importOriginal<typeof import("@/lib/store/apis/guardrailsApi")>()),
	useGetPermissionApprovalsQuery: () => ({ currentData: { enabled, pending: [ticket] } }),
	useResolvePermissionApprovalMutation: () => [vi.fn(), { isLoading: false }],
}));

it("shows a single-use decision and escapes untrusted tool data only for a reviewer", () => {
	enabled = true;
	const html = renderToStaticMarkup(<PermissionApprovals />);
	for (const label of ["remote", "session-a", "upload", "&lt;private&gt;", "Approve once", "Deny", "2 s"]) expect(html).toContain(label);
	enabled = false;
	expect(renderToStaticMarkup(<PermissionApprovals />)).not.toContain("session-a");
});

it("preserves the gateway, budget and policy text across edits and hides disabled model settings", () => {
	const config = {
		agent_type: "workflow",
		approval_timeout_ms: 0,
		classifier: { model: "fixture/demo", denial_budget: 2, soft_deny: ["$defaults", "No updates"] },
	};
	const saved = formToPolicy(policyToForm({ name: "remote", apply_to: ["mcp_tool_call"], detect: { type: "permissions", ...config } }));
	expect(saved.apply_to).toEqual(["mcp_tool_call"]);
	expect(saved.detect).toMatchObject(config);
	expect(saved.action).toBeUndefined();
	const render = (ngila: boolean) => renderToStaticMarkup(<PermissionSettings config={{ ...config, ngila }} set={vi.fn()} />);
	expect(render(true)).toContain("$defaults\nNo updates");
	expect(render(true)).toContain("fixture/demo");
	expect(render(false)).not.toContain("fixture/demo");
	expect(render(false)).toContain("Approval timeout");
});
