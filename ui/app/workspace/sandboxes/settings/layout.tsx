import { createFileRoute } from "@tanstack/react-router";
import { SandboxPage } from "../views/sandboxPage";
export const Route = createFileRoute("/workspace/sandboxes/settings")({ component: () => <SandboxPage page="settings" /> });
