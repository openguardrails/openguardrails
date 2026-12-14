import { cn } from "@/lib/utils";
import { useTranslation } from "react-i18next";

interface Props {
	className?: string;
	icon: React.ReactNode;
	title: string;
	align?: "middle" | "top";
	testIdPrefix?: string;
}

/** Placeholder for a Bifrost feature OpenGuardrails has not built yet. */
export default function UnavailableView({ icon, title, className, align = "middle", testIdPrefix }: Props) {
	const { t } = useTranslation("governance");

	return (
		<div
			className={cn("flex flex-col items-center gap-4 text-center", align === "middle" ? "justify-center" : "justify-start", className)}
			data-testid={testIdPrefix ? `${testIdPrefix}-unavailable` : undefined}
		>
			<div className="text-muted-foreground">{icon}</div>
			<div className="flex flex-col gap-1">
				<h1 className="text-muted-foreground text-xl font-medium">{title}</h1>
				<div className="text-muted-foreground mt-2 max-w-[600px] text-sm font-normal">{t("unavailableDescription")}</div>
			</div>
		</div>
	);
}
