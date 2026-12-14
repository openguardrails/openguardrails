import { createFileRoute } from "@tanstack/react-router";
import ImportVllmSrPage from "./page";

// The parent /workspace/routing-rules route checks the RoutingRules view permission.
export const Route = createFileRoute("/workspace/routing-rules/import")({
	component: ImportVllmSrPage,
});
