import { Button } from "@/components/ui/button";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import type { Signal, SignalQuestionType } from "@/lib/types/signals";
import { SIGNAL_CEL_TYPE_EXAMPLES, signalCelExample } from "@/lib/utils/signals";
import { Copy } from "lucide-react";
import { useTranslation } from "react-i18next";

// CopyableCel is one CEL expression with a copy button.
export function CopyableCel({ expression, testId }: { expression: string; testId?: string }) {
	const { t } = useTranslation("models", { keyPrefix: "signals.help" });
	const { copy } = useCopyToClipboard();
	return (
		<div className="bg-muted/40 flex items-center gap-2 rounded-sm border px-2 py-1" data-testid={testId}>
			<code className="min-w-0 flex-1 truncate font-mono text-xs" title={expression}>
				{expression}
			</code>
			<Button
				type="button"
				variant="ghost"
				size="icon"
				className="size-6 shrink-0"
				aria-label={t("copy")}
				onClick={() => void copy(expression)}
			>
				<Copy className="size-3.5" />
			</Button>
		</div>
	);
}

const TYPES: SignalQuestionType[] = ["choice", "set", "predicate", "score"];

// A keyword rule with vLLM Semantic Router's text functions (no model asked).
const TEXT_FUNCTION_EXAMPLE = 'bm25(last_user_text, ["refund", "invoice"], 0.5).size() > 0 || failed_tool_results >= 2'; // i18n-ignore (CEL example)

// SignalsCelHelp says how a routing rule reads signals: `signals.<name>`,
// its `_p` probability, and has() for an answer that may be unknown. Each
// type gets a copyable example rule, and so does each saved signal.
export function SignalsCelHelp({ signals }: { signals: Signal[] }) {
	const { t } = useTranslation("models", { keyPrefix: "signals" });
	return (
		<div className="space-y-3 rounded-sm border p-4" data-testid="signals-cel-help">
			<div className="space-y-1">
				<h3 className="text-sm font-semibold">{t("help.title")}</h3>
				<p className="text-muted-foreground text-xs leading-relaxed">{t("help.intro")}</p>
			</div>
			<ul className="text-muted-foreground list-disc space-y-1 pl-5 text-xs">
				<li>{t("help.choice")}</li>
				<li>{t("help.set")}</li>
				<li>{t("help.predicate")}</li>
				<li>{t("help.score")}</li>
				<li>{t("help.unknown")}</li>
				<li>{t("help.alias")}</li>
				<li>{t("help.textFunctions")}</li>
			</ul>
			<div className="space-y-2">
				{TYPES.map((type) => (
					<div key={type} className="space-y-1">
						<p className="text-xs font-medium">{t(`types.${type}`)}</p>
						<CopyableCel expression={SIGNAL_CEL_TYPE_EXAMPLES[type]} testId={`signals-cel-example-${type}`} />
					</div>
				))}
			</div>
			<div className="space-y-1">
				<p className="text-xs font-medium">{t("help.textFunctionsTitle")}</p>
				<CopyableCel expression={TEXT_FUNCTION_EXAMPLE} testId="signals-cel-example-text" />
			</div>
			{signals.length > 0 && (
				<div className="space-y-2">
					<p className="text-xs font-medium">{t("help.yourSignals")}</p>
					{signals.map((signal) => (
						<CopyableCel key={signal.name} expression={signalCelExample(signal)} testId={`signals-cel-example-${signal.name}`} />
					))}
				</div>
			)}
		</div>
	);
}
