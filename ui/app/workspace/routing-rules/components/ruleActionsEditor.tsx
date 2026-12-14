import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdownMenu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Textarea } from "@/components/ui/textarea";
import { MAX_ROUTING_ACTIONS, type RoutingActionType } from "@/lib/types/routingActions";
import { type ActionFormError, type ActionFormValues, emptyActionForm, unusedActionTypes } from "@/lib/utils/routingActions";
import { Plus, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";

interface RuleActionsEditorProps {
	value: ActionFormValues[];
	onChange: (next: ActionFormValues[]) => void;
	errors: Record<number, ActionFormError>;
}

// RuleActionsEditor edits what a rule does to the request when it fires: a
// system prompt, header changes, request parameter limits, a fixed answer, or
// tool filtering. At most one action of each type.
export function RuleActionsEditor({ value, onChange, errors }: RuleActionsEditorProps) {
	const { t } = useTranslation("models", { keyPrefix: "ruleActions" });
	const available = unusedActionTypes(value).slice(0, Math.max(0, MAX_ROUTING_ACTIONS - value.length));

	const set = (index: number, changes: Partial<ActionFormValues>) =>
		onChange(value.map((action, i) => (i === index ? { ...action, ...changes } : action)));
	const remove = (index: number) => onChange(value.filter((_, i) => i !== index));
	const add = (type: RoutingActionType) => onChange([...value, emptyActionForm(type)]);

	return (
		<div className="space-y-3" data-testid="rule-actions-editor">
			<div className="flex items-center justify-between">
				<div>
					<Label>{t("title")}</Label>
					<p className="text-muted-foreground mt-0.5 text-xs">{t("help")}</p>
				</div>
				<DropdownMenu>
					<DropdownMenuTrigger asChild>
						<Button
							type="button"
							variant="outline"
							size="sm"
							className="shrink-0 gap-2"
							disabled={available.length === 0}
							data-testid="rule-action-add"
						>
							<Plus className="h-4 w-4" />
							{t("add")}
						</Button>
					</DropdownMenuTrigger>
					<DropdownMenuContent align="end">
						{available.map((type) => (
							<DropdownMenuItem key={type} className="cursor-pointer" onClick={() => add(type)} data-testid={`rule-action-add-${type}`}>
								{t(`types.${type}`)}
							</DropdownMenuItem>
						))}
					</DropdownMenuContent>
				</DropdownMenu>
			</div>

			{value.length === 0 && <p className="text-muted-foreground text-xs">{t("none")}</p>}

			{value.map((action, index) => {
				const id = `rule-action-${index}`;
				const error = errors[index];
				return (
					<div key={`${action.type}-${index}`} className="space-y-3 rounded-sm border p-3" data-testid={`rule-action-${action.type}`}>
						<div className="flex items-center justify-between gap-2">
							<div>
								<p className="text-sm font-medium">{t(`types.${action.type}`)}</p>
								<p className="text-muted-foreground text-xs">{t(`typeHelp.${action.type}`)}</p>
							</div>
							<Button
								type="button"
								variant="ghost"
								size="icon"
								className="size-8"
								onClick={() => remove(index)}
								aria-label={t("remove", { type: t(`types.${action.type}`) })}
								data-testid={`rule-action-remove-${action.type}`}
							>
								<Trash2 className="size-4" />
							</Button>
						</div>

						{action.type === "system_prompt" && (
							<>
								<Textarea
									id={`${id}-prompt`}
									aria-label={t("fields.systemPrompt")}
									value={action.system_prompt}
									onChange={(event) => set(index, { system_prompt: event.target.value })}
									placeholder={t("fields.systemPromptPlaceholder")}
									rows={3}
									data-testid="rule-action-system-prompt"
								/>
								<div className="space-y-1.5">
									<Label htmlFor={`${id}-mode`}>{t("fields.promptMode")}</Label>
									<Select
										value={action.prompt_mode}
										onValueChange={(mode) => set(index, { prompt_mode: mode as ActionFormValues["prompt_mode"] })}
									>
										<SelectTrigger id={`${id}-mode`} className="w-full md:w-60">
											<SelectValue />
										</SelectTrigger>
										<SelectContent>
											<SelectItem value="insert">{t("fields.promptInsert")}</SelectItem>
											<SelectItem value="replace">{t("fields.promptReplace")}</SelectItem>
										</SelectContent>
									</Select>
								</div>
							</>
						)}

						{action.type === "header_mutation" && (
							<div className="grid gap-3 md:grid-cols-3">
								{(["header_add", "header_update", "header_delete"] as const).map((field) => (
									<div key={field} className="space-y-1.5">
										<Label htmlFor={`${id}-${field}`}>{t(`fields.${field}`)}</Label>
										<Textarea
											id={`${id}-${field}`}
											className="font-mono text-xs"
											value={action[field]}
											onChange={(event) => set(index, { [field]: event.target.value })}
											placeholder={field === "header_delete" ? "x-debug" : "X-Lane: fast"} // i18n-ignore (header example)
											rows={3}
											spellCheck={false}
											data-testid={`rule-action-${field}`}
										/>
									</div>
								))}
								<p className="text-muted-foreground text-xs md:col-span-3">{t("fields.headersHelp")}</p>
							</div>
						)}

						{action.type === "request_params" && (
							<>
								<div className="grid gap-3 md:grid-cols-3">
									{(["default_max_tokens", "max_tokens_limit", "max_n"] as const).map((field) => (
										<div key={field} className="space-y-1.5">
											<Label htmlFor={`${id}-${field}`}>{t(`fields.${field}`)}</Label>
											<Input
												id={`${id}-${field}`}
												type="text"
												inputMode="numeric"
												value={action[field]}
												onChange={(event) => set(index, { [field]: event.target.value })}
												data-testid={`rule-action-${field}`}
											/>
										</div>
									))}
								</div>
								<div className="space-y-1.5">
									<Label htmlFor={`${id}-blocked`}>{t("fields.blocked_params")}</Label>
									<Input
										id={`${id}-blocked`}
										className="font-mono"
										value={action.blocked_params}
										onChange={(event) => set(index, { blocked_params: event.target.value })}
										placeholder="logprobs, top_logprobs" // i18n-ignore (parameter names)
										data-testid="rule-action-blocked-params"
									/>
								</div>
								<div className="space-y-1.5">
									<Label htmlFor={`${id}-set`}>{t("fields.params_set")}</Label>
									<Textarea
										id={`${id}-set`}
										className="font-mono text-xs"
										value={action.params_set}
										onChange={(event) => set(index, { params_set: event.target.value })}
										placeholder='{"temperature": 0.2}' // i18n-ignore (JSON example)
										rows={3}
										spellCheck={false}
										data-testid="rule-action-params-set"
									/>
									<p className="text-muted-foreground text-xs">{t("fields.params_setHelp")}</p>
								</div>
							</>
						)}

						{action.type === "fast_response" && (
							<>
								<Textarea
									aria-label={t("fields.message")}
									value={action.message}
									onChange={(event) => set(index, { message: event.target.value })}
									placeholder={t("fields.messagePlaceholder")}
									rows={3}
									data-testid="rule-action-message"
								/>
								<div className="flex items-center justify-between gap-4">
									<div className="space-y-0.5">
										<Label htmlFor={`${id}-block`}>{t("fields.block")}</Label>
										<p className="text-muted-foreground text-xs">{t("fields.blockHelp")}</p>
									</div>
									<Switch
										id={`${id}-block`}
										checked={action.block}
										onCheckedChange={(block) => set(index, { block })}
										data-testid="rule-action-block"
									/>
								</div>
							</>
						)}

						{action.type === "tools" && (
							<>
								<div className="space-y-1.5">
									<Label htmlFor={`${id}-tools-mode`}>{t("fields.toolsMode")}</Label>
									<Select
										value={action.tools_mode}
										onValueChange={(mode) => set(index, { tools_mode: mode as ActionFormValues["tools_mode"] })}
									>
										<SelectTrigger id={`${id}-tools-mode`} className="w-full md:w-60" data-testid="rule-action-tools-mode">
											<SelectValue />
										</SelectTrigger>
										<SelectContent>
											{(["passthrough", "filtered", "none"] as const).map((mode) => (
												<SelectItem key={mode} value={mode}>
													{t(`fields.tools_${mode}`)}
												</SelectItem>
											))}
										</SelectContent>
									</Select>
								</div>
								{action.tools_mode === "filtered" && (
									<div className="grid gap-3 md:grid-cols-2">
										{(["allow_tools", "block_tools"] as const).map((field) => (
											<div key={field} className="space-y-1.5">
												<Label htmlFor={`${id}-${field}`}>{t(`fields.${field}`)}</Label>
												<Input
													id={`${id}-${field}`}
													className="font-mono"
													value={action[field]}
													onChange={(event) => set(index, { [field]: event.target.value })}
													data-testid={`rule-action-${field}`}
												/>
											</div>
										))}
										<p className="text-muted-foreground text-xs md:col-span-2">{t("fields.toolsHelp")}</p>
									</div>
								)}
							</>
						)}

						{error && (
							<p className="text-destructive text-xs" role="alert" data-testid={`rule-action-error-${action.type}`}>
								{t(`errors.${error.key}`, error.values)}
							</p>
						)}
					</div>
				);
			})}
		</div>
	);
}
