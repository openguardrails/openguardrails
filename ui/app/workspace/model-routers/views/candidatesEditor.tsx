import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { ModelRouterCandidate, ModelRouterTarget } from "@/lib/types/complexityRouter";
import { DBKey } from "@/lib/types/governance";
import type { TFunction } from "i18next";
import { ArrowDown, ArrowUp, Plus, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";

// The most candidates a router takes (one choice question's options).
export const MAX_CANDIDATES = 20;
const ANY_KEY = "__any__";

export interface CandidateFormData {
	provider: string;
	model: string;
	key_id: string;
	description: string;
	// Text, so an emptied field stays empty: blank means unset.
	quality: string;
	// "provider/model" routes, comma-separated.
	fallbacks: string;
}

export const EMPTY_CANDIDATE: CandidateFormData = { provider: "", model: "", key_id: "", description: "", quality: "", fallbacks: "" };

// toCandidateForms reads a candidate router's saved targets.
export function toCandidateForms(targets: (ModelRouterTarget | ModelRouterCandidate)[] | undefined): CandidateFormData[] {
	return (targets ?? []).map((raw) => {
		const target = raw as ModelRouterCandidate;
		return {
			provider: target.provider ?? "",
			model: target.model ?? "",
			key_id: target.key_id ?? "",
			description: target.description ?? "",
			quality: target.quality === undefined ? "" : String(target.quality),
			fallbacks: (target.fallbacks ?? []).map((f) => (typeof f === "string" ? f : `${f.provider}/${f.model ?? ""}`)).join(", "),
		};
	});
}

// toCandidatePayload is what PUT …/targets takes for a candidate router.
export function toCandidatePayload(candidates: CandidateFormData[]): ModelRouterCandidate[] {
	return candidates.map((c) => {
		const fallbacks = c.fallbacks
			.split(",")
			.map((f) => f.trim())
			.filter(Boolean);
		return {
			...(c.provider.trim() ? { provider: c.provider.trim() } : {}),
			...(c.model.trim() ? { model: c.model.trim() } : {}),
			...(c.key_id && c.provider.trim() ? { key_id: c.key_id } : {}),
			...(c.description.trim() ? { description: c.description.trim() } : {}),
			...(c.quality.trim() !== "" ? { quality: Number(c.quality) } : {}),
			...(fallbacks.length ? { fallbacks } : {}),
		};
	});
}

// validateCandidates checks the candidates the way the gateway does: each
// sets a model, quality is 0-1, a route appears once, at most 20. Errors by
// row index; "list" for the whole list.
export function validateCandidates(candidates: CandidateFormData[], t: TFunction<"models">): Record<string, string> {
	const errors: Record<string, string> = {};
	const prefix = "routing.modelRouters.candidates";
	if (candidates.length > MAX_CANDIDATES) errors.list = t(`${prefix}.tooMany`, { max: MAX_CANDIDATES });
	const seen = new Set<string>();
	candidates.forEach((c, i) => {
		const route = (c.provider.trim() ? `${c.provider.trim()}/${c.model.trim()}` : c.model.trim()).toLowerCase();
		const quality = Number(c.quality);
		if (!c.model.trim()) errors[i] = t(`${prefix}.modelRequired`);
		else if (c.quality.trim() !== "" && (Number.isNaN(quality) || quality < 0 || quality > 1)) errors[i] = t(`${prefix}.qualityRange`);
		else if (seen.has(route)) errors[i] = t(`${prefix}.duplicate`);
		else if (c.fallbacks.split(",").some((f) => f.trim() && !f.includes("/"))) errors[i] = t(`${prefix}.fallbackFormat`);
		seen.add(route);
	});
	return errors;
}

interface CandidatesEditorProps {
	candidates: CandidateFormData[];
	onChange: (next: CandidateFormData[]) => void;
	errors: Record<string, string>;
	configuredProviders: string[];
	keys: DBKey[];
	disabled?: boolean;
	// Which fields matter: `targets` reads descriptions, `multi_factor` quality.
	classifier: string;
}

// CandidatesEditor lists a candidate router's models in order (an escalation
// tries them in this order unless it orders by cost).
export function CandidatesEditor({ candidates, onChange, errors, configuredProviders, keys, disabled, classifier }: CandidatesEditorProps) {
	const { t } = useTranslation("models", { keyPrefix: "routing.modelRouters.candidates" });
	const set = (i: number, patch: Partial<CandidateFormData>) => onChange(candidates.map((c, j) => (j === i ? { ...c, ...patch } : c)));
	const move = (i: number, by: number) => {
		const next = [...candidates];
		const [row] = next.splice(i, 1);
		next.splice(i + by, 0, row);
		onChange(next);
	};
	return (
		<div className="space-y-3" data-testid="model-router-candidates">
			<p className="text-muted-foreground text-sm">{t(`help.${classifier as "targets" | "multi_factor" | "escalate"}`)}</p>
			{candidates.map((c, i) => {
				const providerKeys = keys.filter((key) => key.provider === c.provider);
				return (
					<div key={i} className="bg-card space-y-3 rounded-sm border p-3" data-testid={`model-router-candidate-${i}`}>
						<div className="flex items-center justify-between gap-2">
							<span className="text-muted-foreground font-mono text-xs">#{i + 1}</span>
							<div className="flex gap-1">
								<Button
									type="button"
									variant="ghost"
									size="icon"
									aria-label={t("moveUp")}
									disabled={disabled || i === 0}
									onClick={() => move(i, -1)}
								>
									<ArrowUp className="size-3.5" />
								</Button>
								<Button
									type="button"
									variant="ghost"
									size="icon"
									aria-label={t("moveDown")}
									disabled={disabled || i === candidates.length - 1}
									onClick={() => move(i, 1)}
								>
									<ArrowDown className="size-3.5" />
								</Button>
								<Button
									type="button"
									variant="ghost"
									size="icon"
									aria-label={t("remove")}
									disabled={disabled}
									onClick={() => onChange(candidates.filter((_, j) => j !== i))}
									data-testid={`model-router-candidate-remove-${i}`}
								>
									<Trash2 className="size-3.5" />
								</Button>
							</div>
						</div>
						<div className="grid gap-3 md:grid-cols-3">
							<div className="space-y-1">
								<Label>{t("provider")}</Label>
								<Select value={c.provider || undefined} onValueChange={(provider) => set(i, { provider, key_id: "" })} disabled={disabled}>
									<SelectTrigger className="w-full" data-testid={`model-router-candidate-provider-${i}`}>
										<SelectValue placeholder={t("providerPlaceholder")} />
									</SelectTrigger>
									<SelectContent>
										{configuredProviders.map((p) => (
											<SelectItem key={p} value={p}>
												{p}
											</SelectItem>
										))}
									</SelectContent>
								</Select>
							</div>
							<div className="space-y-1">
								<Label>{t("model")}</Label>
								<Input
									value={c.model}
									disabled={disabled}
									onChange={(e) => set(i, { model: e.target.value })}
									data-testid={`model-router-candidate-model-${i}`}
								/>
							</div>
							<div className="space-y-1">
								<Label>{t("key")}</Label>
								<Select
									value={c.key_id || ANY_KEY}
									onValueChange={(key) => set(i, { key_id: key === ANY_KEY ? "" : key })}
									disabled={disabled || !c.provider}
								>
									<SelectTrigger className="w-full">
										<SelectValue />
									</SelectTrigger>
									<SelectContent>
										<SelectItem value={ANY_KEY}>{t("anyKey")}</SelectItem>
										{providerKeys.map((key) => (
											<SelectItem key={key.key_id} value={key.key_id}>
												{key.name}
											</SelectItem>
										))}
									</SelectContent>
								</Select>
							</div>
							<div className="space-y-1 md:col-span-2">
								<Label>{t("description")}</Label>
								<Input
									value={c.description}
									disabled={disabled}
									placeholder={classifier === "targets" ? t("descriptionPlaceholder") : undefined}
									onChange={(e) => set(i, { description: e.target.value })}
									data-testid={`model-router-candidate-description-${i}`}
								/>
							</div>
							<div className="space-y-1">
								<Label>{t("quality")}</Label>
								<Input
									type="number"
									step="0.05"
									min={0}
									max={1}
									value={c.quality}
									disabled={disabled}
									onChange={(e) => set(i, { quality: e.target.value })}
									data-testid={`model-router-candidate-quality-${i}`}
								/>
							</div>
							<div className="space-y-1 md:col-span-3">
								<Label>{t("fallbacks")}</Label>
								<Input
									value={c.fallbacks}
									disabled={disabled}
									placeholder={t("fallbacksPlaceholder")}
									onChange={(e) => set(i, { fallbacks: e.target.value })}
								/>
							</div>
						</div>
						{errors[i] && <p className="text-destructive text-xs">{errors[i]}</p>}
					</div>
				);
			})}
			{errors.list && <p className="text-destructive text-sm">{errors.list}</p>}
			<Button
				type="button"
				variant="outline"
				size="sm"
				disabled={disabled || candidates.length >= MAX_CANDIDATES}
				onClick={() => onChange([...candidates, EMPTY_CANDIDATE])}
				data-testid="model-router-candidate-add"
			>
				<Plus className="size-3.5" />
				{t("add")}
			</Button>
		</div>
	);
}
