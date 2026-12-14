import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import { useTestSignalDraftMutation } from "@/lib/store/apis/signalsApi";
import type { Signal, SignalTestResult } from "@/lib/types/signals";
import { formatLabelProbabilities, formatProbability, formatSignalValue } from "@/lib/utils/signals";
import { FlaskConical, LoaderCircle } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";

interface SignalTestBoxProps {
	// The editor's current draft, or null when it does not validate yet.
	getSignal: () => Signal | null;
	disabled?: boolean;
	// A response-stage signal is asked about an answer: the box takes one too.
	answerStage?: boolean;
}

// SignalTestBox asks the editor's unsaved question about a sample prompt, so
// a question can be tuned before it is saved and any rule reads it.
export function SignalTestBox({ getSignal, disabled, answerStage }: SignalTestBoxProps) {
	const { t } = useTranslation("models", { keyPrefix: "signals.test" });
	const [text, setText] = useState("");
	const [answer, setAnswer] = useState("");
	const [result, setResult] = useState<SignalTestResult | null>(null);
	const [error, setError] = useState<string | null>(null);
	const [testDraft, { isLoading }] = useTestSignalDraftMutation();

	const run = async () => {
		setError(null);
		setResult(null);
		const signal = getSignal();
		if (!signal) {
			setError(t("fixErrors"));
			return;
		}
		try {
			setResult(await testDraft({ signal, text, ...(answerStage ? { answer } : {}) }).unwrap());
		} catch (err) {
			setError(getErrorMessage(err));
		}
	};

	return (
		<div className="space-y-3 rounded-sm border p-4" data-testid="signal-test-box">
			<div className="space-y-0.5">
				<Label htmlFor="signal-test-text">{t("title")}</Label>
				<p className="text-muted-foreground text-xs">{t("help")}</p>
			</div>
			<Textarea
				id="signal-test-text"
				value={text}
				onChange={(event) => setText(event.target.value)}
				placeholder={t("placeholder")}
				rows={3}
				data-testid="signal-test-input"
			/>
			{answerStage && (
				<div className="space-y-1">
					<Label htmlFor="signal-test-answer">{t("answer")}</Label>
					<Textarea
						id="signal-test-answer"
						value={answer}
						onChange={(event) => setAnswer(event.target.value)}
						placeholder={t("answerPlaceholder")}
						rows={3}
						data-testid="signal-test-answer"
					/>
				</div>
			)}
			<div className="flex justify-end">
				<Button
					type="button"
					size="sm"
					variant="outline"
					onClick={() => void run()}
					disabled={disabled || isLoading || !text.trim() || (answerStage && !answer.trim())}
					data-testid="signal-test-button"
				>
					{isLoading ? <LoaderCircle className="size-3.5 animate-spin" /> : <FlaskConical className="size-3.5" />}
					{t("run")}
				</Button>
			</div>
			{error && (
				<p className="text-destructive text-sm" role="alert" data-testid="signal-test-error">
					{error}
				</p>
			)}
			{result && <SignalTestResultView result={result} />}
		</div>
	);
}

export function SignalTestResultView({ result }: { result: SignalTestResult }) {
	const { t } = useTranslation("models", { keyPrefix: "signals.test" });
	const rows: Array<[string, string]> = [
		[t("value"), result.known ? formatSignalValue(result.value) : t("unknown")],
		...(result.probability !== undefined ? ([[t("probability"), formatProbability(result.probability)]] as Array<[string, string]>) : []),
		...(result.confidence !== undefined ? ([[t("confidence"), formatProbability(result.confidence)]] as Array<[string, string]>) : []),
		...(result.probabilities
			? ([[t("labelProbabilities"), formatLabelProbabilities(result.probabilities)]] as Array<[string, string]>)
			: []),
		[t("latency"), t("latencyValue", { ms: Math.round(result.latency_ms ?? 0) })],
		[t("model"), result.model || "-"],
	];
	return (
		<div className="bg-muted/40 space-y-1 rounded-sm border p-3 text-sm" data-testid="signal-test-result">
			<dl className="grid grid-cols-[8rem_1fr] gap-x-3 gap-y-1">
				{rows.map(([label, value]) => (
					<div key={label} className="contents">
						<dt className="text-muted-foreground">{label}</dt>
						<dd className="font-mono break-all">{value}</dd>
					</div>
				))}
			</dl>
			{result.reason && <p className="text-muted-foreground text-xs">{t("reason", { reason: result.reason })}</p>}
			{result.error && <p className="text-destructive text-xs">{t("errorLine", { error: result.error })}</p>}
		</div>
	);
}
