import NumberAndSelect from "@/components/ui/numberAndSelect";
import { budgetResetDurationOptions, resetDurationOptions } from "@/lib/constants/governance";
import { useTranslation } from "react-i18next";

export interface RateLimitDraft {
	token_max_limit?: number | null;
	token_reset_duration?: string | null;
	request_max_limit?: number | null;
	request_reset_duration?: string | null;
}

/** Windows an access-profile budget may use. */
const PROFILE_WINDOWS = new Set(["1h", "1d", "1w", "1M", "1Q"]);
export const profileBudgetOptions = budgetResetDurationOptions.filter((o) => PROFILE_WINDOWS.has(o.value));

/** Token and request limits, each with its own window. */
export function RateLimitEditor({ idPrefix, value, onChange }: { idPrefix: string; value: RateLimitDraft | null | undefined; onChange: (v: RateLimitDraft) => void }) {
	const { t } = useTranslation("org");
	const v = value ?? {};
	return (
		<div className="grid grid-cols-1 gap-4 md:grid-cols-2">
			<div className="space-y-1">
				<NumberAndSelect
					id={`${idPrefix}-tokens`}
					label={t("limits.tokenLimit")}
					value={v.token_max_limit ?? undefined}
					onChangeNumber={(n) => onChange({ ...v, token_max_limit: n ?? null, token_reset_duration: v.token_reset_duration ?? "1h" })}
					selectValue={v.token_reset_duration ?? "1h"}
					onChangeSelect={(d) => onChange({ ...v, token_reset_duration: d })}
					options={resetDurationOptions}
				/>
			</div>
			<div className="space-y-1">
				<NumberAndSelect
					id={`${idPrefix}-requests`}
					label={t("limits.requestLimit")}
					value={v.request_max_limit ?? undefined}
					onChangeNumber={(n) => onChange({ ...v, request_max_limit: n ?? null, request_reset_duration: v.request_reset_duration ?? "1h" })}
					selectValue={v.request_reset_duration ?? "1h"}
					onChangeSelect={(d) => onChange({ ...v, request_reset_duration: d })}
					options={resetDurationOptions}
				/>
			</div>
		</div>
	);
}

/** Drops an empty rate limit, so a form with nothing typed sends none. */
export function cleanRateLimit(r: RateLimitDraft | null | undefined): RateLimitDraft | null {
	if (!r) return null;
	const out: RateLimitDraft = {};
	if (r.token_max_limit != null) {
		out.token_max_limit = r.token_max_limit;
		out.token_reset_duration = r.token_reset_duration ?? "1h";
	}
	if (r.request_max_limit != null) {
		out.request_max_limit = r.request_max_limit;
		out.request_reset_duration = r.request_reset_duration ?? "1h";
	}
	return Object.keys(out).length ? out : null;
}
