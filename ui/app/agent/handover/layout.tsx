import { createFileRoute } from "@tanstack/react-router";

import AgentHandoverPage from "./page";

// Public landing page shown after OpenGuardrails Agent browser sign-in completes.
export const Route = createFileRoute("/agent/handover")({
	component: AgentHandoverPage,
});