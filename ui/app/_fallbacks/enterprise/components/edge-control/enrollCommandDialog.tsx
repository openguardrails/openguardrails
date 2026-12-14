import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { getExampleBaseUrl } from "@/lib/utils/port";
import { Check, Copy } from "lucide-react";
import { useTranslation } from "react-i18next";
import { MANAGED_CONFIG_PATHS, enrollCommand, managedConfig } from "./devices.utils";

function CopyBlock({ text, testId }: { text: string; testId: string }) {
	const { t } = useTranslation("config");
	const { copy, copied } = useCopyToClipboard();
	return (
		<div className="flex items-start gap-2 rounded-sm border p-3">
			<pre className="min-w-0 flex-1 font-mono text-sm break-all whitespace-pre-wrap" data-testid={testId}>
				{text}
			</pre>
			<Button variant="ghost" size="sm" aria-label={t("edge.tokens.copy")} onClick={() => copy(text)} data-testid={`${testId}-copy`}>
				{copied ? <Check className="h-4 w-4" /> : <Copy className="h-4 w-4" />}
			</Button>
		</div>
	);
}

/** Shown once, right after a token is created: the ways to use it. */
export function EnrollCommandDialog({ token, onClose }: { token: string | null; onClose: () => void }) {
	const { t } = useTranslation("config");
	const gateway = getExampleBaseUrl();
	return (
		<Dialog open={!!token} onOpenChange={(open) => !open && onClose()}>
			<DialogContent data-testid="edge-token-dialog" className="sm:max-w-2xl">
				<DialogHeader>
					<DialogTitle>{t("edge.devices.add")}</DialogTitle>
					<DialogDescription>{t("edge.tokens.reveal")}</DialogDescription>
				</DialogHeader>
				{token && (
					<Tabs defaultValue="command">
						<TabsList className="rounded-sm">
							<TabsTrigger value="command" data-testid="edge-token-tab-command">
								{t("edge.tokens.tabCommand")}
							</TabsTrigger>
							<TabsTrigger value="managed" data-testid="edge-token-tab-managed">
								{t("edge.tokens.tabManaged")}
							</TabsTrigger>
						</TabsList>
						<TabsContent value="command" className="space-y-2 pt-2">
							<CopyBlock text={enrollCommand(gateway, token)} testId="edge-token-command" />
							<p className="text-muted-foreground text-sm">{t("edge.tokens.signInHint")}</p>
						</TabsContent>
						<TabsContent value="managed" className="space-y-2 pt-2">
							<p className="text-muted-foreground text-sm">{t("edge.tokens.managedHint")}</p>
							<CopyBlock text={managedConfig(gateway, token)} testId="edge-token-managed" />
							<ul className="space-y-1 text-sm" data-testid="edge-token-managed-paths">
								{MANAGED_CONFIG_PATHS.map((p) => (
									<li key={p.os} className="flex gap-2">
										<span className="text-muted-foreground w-20 shrink-0">{p.os}</span>
										<code className="font-mono break-all">{p.path}</code>
									</li>
								))}
							</ul>
						</TabsContent>
					</Tabs>
				)}
				<DialogFooter>
					<Button onClick={onClose} data-testid="edge-token-done-btn">
						{t("edge.tokens.done")}
					</Button>
				</DialogFooter>
			</DialogContent>
		</Dialog>
	);
}
