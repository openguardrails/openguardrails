import PageTitle from "@/components/pageTitle";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { useBranding } from "@/lib/hooks/useBranding";
import { getErrorMessage } from "@/lib/store";
import { useGetBrandingQuery, useResetBrandingMutation, useUpdateBrandingMutation } from "@/lib/store/apis/brandingApi";
import { RbacOperation, RbacResource, useRbac } from "@enterprise/lib";
import { Upload } from "lucide-react";
import { useTheme } from "next-themes";
import { useRef } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

/** Matches the gateway's per-image cap (MAX_IMAGE_BYTES in handlers/branding.rs). */
const MAX_IMAGE_KB = 512;
const ACCEPTED_TYPES = ["image/png", "image/jpeg", "image/webp", "image/gif", "image/svg+xml"];

type Slot = "logo" | "icon";

function readAsDataUrl(file: File): Promise<string> {
	return new Promise((resolve, reject) => {
		const reader = new FileReader();
		reader.onload = () => resolve(String(reader.result));
		reader.onerror = () => reject(reader.error);
		reader.readAsDataURL(file);
	});
}

/**
 * White-labeling: replace the OpenGuardrails logo and icon. Every branded surface
 * (sidebar, top bar, login page) reads the result through useBranding.
 */
export default function BrandingView() {
	const { t } = useTranslation("config");
	const { resolvedTheme } = useTheme();
	const canUpdate = useRbac(RbacResource.Settings, RbacOperation.Update);
	const { data: branding, isLoading } = useGetBrandingQuery();
	const { logoSrc, iconSrc } = useBranding(resolvedTheme === "dark");
	const [updateBranding, { isLoading: saving }] = useUpdateBrandingMutation();
	const [resetBranding, { isLoading: resetting }] = useResetBrandingMutation();
	const busy = isLoading || saving || resetting || !canUpdate;

	const save = async (payload: Partial<Record<Slot, string>>) => {
		try {
			await updateBranding(payload).unwrap();
			toast.success(t("branding.saved"));
		} catch (error) {
			toast.error(getErrorMessage(error));
		}
	};

	const upload = async (slot: Slot, file: File | undefined) => {
		if (!file) return;
		if (!ACCEPTED_TYPES.includes(file.type)) {
			toast.error(t("branding.unsupported"));
			return;
		}
		if (file.size > MAX_IMAGE_KB * 1024) {
			toast.error(t("branding.tooLarge", { size: MAX_IMAGE_KB }));
			return;
		}
		await save({ [slot]: await readAsDataUrl(file) });
	};

	const reset = async () => {
		try {
			await resetBranding().unwrap();
			toast.success(t("branding.resetDone"));
		} catch (error) {
			toast.error(getErrorMessage(error));
		}
	};

	return (
		<div className="mx-auto w-full max-w-4xl space-y-4" data-testid="branding-view">
			<PageTitle title={t("branding.title")}>{t("branding.description")}</PageTitle>
			{!canUpdate && <p className="text-muted-foreground text-sm">{t("branding.noAccess")}</p>}
			<SlotCard
				slot="logo"
				title={t("branding.logoTitle")}
				help={t("branding.logoHelp")}
				src={logoSrc}
				previewAlt={t("branding.logoPreview")}
				custom={!!branding?.has_logo}
				disabled={busy}
				onUpload={upload}
				onClear={() => save({ logo: "" })}
			/>
			<SlotCard
				slot="icon"
				title={t("branding.iconTitle")}
				help={t("branding.iconHelp")}
				src={iconSrc}
				previewAlt={t("branding.iconPreview")}
				custom={!!branding?.has_icon}
				disabled={busy}
				onUpload={upload}
				onClear={() => save({ icon: "" })}
			/>
			<div className="flex items-center justify-between gap-4">
				<p className="text-muted-foreground text-xs">{t("branding.fileHint", { size: MAX_IMAGE_KB })}</p>
				<Button variant="outline" size="sm" disabled={busy || !branding?.enabled} onClick={reset} data-testid="branding-reset-btn">
					{t("branding.resetAll")}
				</Button>
			</div>
		</div>
	);
}

interface SlotCardProps {
	slot: Slot;
	title: string;
	help: string;
	src: string;
	previewAlt: string;
	custom: boolean;
	disabled: boolean;
	onUpload: (slot: Slot, file: File | undefined) => void;
	onClear: () => void;
}

function SlotCard({ slot, title, help, src, previewAlt, custom, disabled, onUpload, onClear }: SlotCardProps) {
	const { t } = useTranslation("config");
	const input = useRef<HTMLInputElement>(null);
	return (
		<div
			className="flex flex-col gap-4 rounded-sm border p-4 sm:flex-row sm:items-center sm:justify-between"
			data-testid={`branding-${slot}`}
		>
			<div className="space-y-1">
				<div className="flex items-center gap-2">
					<h3 className="text-sm font-medium">{title}</h3>
					<Badge variant={custom ? "default" : "secondary"}>{custom ? t("branding.custom") : t("branding.default")}</Badge>
				</div>
				<p className="text-muted-foreground text-sm">{help}</p>
			</div>
			<div className="flex shrink-0 items-center gap-3">
				<div className="bg-muted flex h-12 min-w-12 items-center justify-center rounded-sm px-2">
					<img src={src} alt={previewAlt} className={slot === "logo" ? "max-h-8 max-w-[180px] object-contain" : "size-8 object-contain"} />
				</div>
				<input
					ref={input}
					type="file"
					accept={ACCEPTED_TYPES.join(",")}
					className="hidden"
					data-testid={`branding-${slot}-input`}
					onChange={(event) => {
						onUpload(slot, event.target.files?.[0]);
						event.target.value = "";
					}}
				/>
				<Button
					variant="outline"
					size="sm"
					disabled={disabled}
					onClick={() => input.current?.click()}
					data-testid={`branding-${slot}-upload`}
				>
					<Upload aria-hidden="true" />
					{custom ? t("branding.replace") : t("branding.upload")}
				</Button>
				{custom && (
					<Button variant="ghost" size="sm" disabled={disabled} onClick={onClear} data-testid={`branding-${slot}-clear`}>
						{t("branding.useDefault")}
					</Button>
				)}
			</div>
		</div>
	);
}
