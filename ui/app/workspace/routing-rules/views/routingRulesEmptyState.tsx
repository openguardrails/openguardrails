import { Button } from "@/components/ui/button";
import { Link } from "@tanstack/react-router";
import { Route } from "lucide-react";
import { ArrowUpRight } from "lucide-react";
import { useTranslation } from "react-i18next";

const ROUTING_RULES_DOCS_URL = "https://openguardrails.com/docs/providers/routing-rules";

interface RoutingRulesEmptyStateProps {
	onAddClick: () => void;
	canCreate?: boolean;
}

export function RoutingRulesEmptyState({ onAddClick, canCreate = true }: RoutingRulesEmptyStateProps) {
	const { t } = useTranslation("models");
	return (
		<div
			className="flex min-h-[80vh] w-full flex-col items-center justify-center gap-4 py-16 text-center"
			data-testid="routing-rules-empty-state"
		>
			<div className="text-muted-foreground">
				<Route className="h-[5.5rem] w-[5.5rem]" strokeWidth={1} />
			</div>
			<div className="flex flex-col gap-1">
				<h1 className="text-muted-foreground text-xl font-medium">{t("routing.rulesEmptyTitle")}</h1>
				<div className="text-muted-foreground mx-auto mt-2 w-full max-w-[600px] text-sm font-normal">
					{t("routing.rulesEmptyDescription")}
				</div>
				<div className="mx-auto mt-6 flex flex-row flex-wrap items-center justify-center gap-2">
					<Button
						variant="outline"
						aria-label={t("routing.readMoreAria")}
						data-testid="routing-rules-empty-read-more"
						onClick={() => {
							window.open(`${ROUTING_RULES_DOCS_URL}`, "_blank", "noopener,noreferrer");
						}}
					>
						{t("routing.readMore")} <ArrowUpRight className="text-muted-foreground h-3 w-3" />
					</Button>
					{canCreate && (
						<Button variant="outline" asChild data-testid="routing-rules-empty-import">
							<Link to="/workspace/routing-rules/import">{t("vllmImport.open")}</Link>
						</Button>
					)}
					<Button data-testid="create-routing-rule-btn" onClick={onAddClick} disabled={!canCreate}>
						{t("routing.newRule")}
					</Button>
				</div>
			</div>
		</div>
	);
}
