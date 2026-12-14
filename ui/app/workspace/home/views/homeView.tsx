import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { getEndpointUrl, getExampleBaseUrl } from "@/lib/utils/port";
import { useTheme } from "next-themes";
import { useBranding } from "@/lib/hooks/useBranding";
import { Link } from "@tanstack/react-router";
import { ArrowUpRight, Bot, Check, Copy, History, KeyRound, ScrollText, ShieldCheck, Terminal, TriangleAlert } from "lucide-react";
import { useRef, useState } from "react";
import { useTranslation } from "react-i18next";

/** Quickstart snippets; `base` is the gateway's externally reachable URL. Exported for tests. */
export function quickstartSnippets(base: string) {
	return {
		openai: `from openai import OpenAI

client = OpenAI(
    base_url="${base}/openai",
    api_key="dummy",  # provider keys live in the gateway; or pass a virtual key
)
resp = client.chat.completions.create(
    model="openai/gpt-4o-mini",
    messages=[{"role": "user", "content": "Hello"}],
)`,
		anthropic: `import anthropic

client = anthropic.Anthropic(
    base_url="${base}/anthropic",
    api_key="dummy",
)
msg = client.messages.create(
    model="claude-sonnet-4-5",
    max_tokens=1024,
    messages=[{"role": "user", "content": "Hello"}],
)`,
		claudeCode: `# Route Claude Code through OpenGuardrails
export ANTHROPIC_BASE_URL="${base}/anthropic"
export ANTHROPIC_API_KEY="<virtual key or dummy>"
claude

# or run the ogr CLI launcher, which wires up the base URL and key for you
ogr`,
		codex: `# ~/.codex/config.toml
model = "openai/gpt-5"
model_provider = "ngila"

[model_providers.ngila]
name = "OpenGuardrails"
base_url = "${base}/openai/v1"
env_key = "OGR_API_KEY"
wire_api = "responses"
supports_websockets = false

# then: export OGR_API_KEY="<virtual key>" && codex
# or run the ogr CLI launcher and pick Codex`,
		curl: `curl ${base}/v1/chat/completions \\
  -H "Content-Type: application/json" \\
  -d '{"model": "openai/gpt-4o-mini", "messages": [{"role": "user", "content": "Hello"}]}'`,
	};
}

function CodeBlock({ code, testId, showCopyLabel = false }: { code: string; testId?: string; showCopyLabel?: boolean }) {
	const { t } = useTranslation("guardrails");
	const [copied, setCopied] = useState(false);
	const contentRef = useRef<HTMLPreElement>(null);

	async function copy() {
		try {
			if (!navigator.clipboard) throw new Error("Clipboard API unavailable");
			await navigator.clipboard.writeText(code);
		} catch {
			const selection = window.getSelection();
			if (!selection || !contentRef.current) return;
			const range = document.createRange();
			range.selectNodeContents(contentRef.current);
			selection.removeAllRanges();
			selection.addRange(range);
			if (!document.execCommand("copy")) return;
			selection.removeAllRanges();
		}
		setCopied(true);
		setTimeout(() => setCopied(false), 1500);
	}

	return (
		<div className="relative">
			<Button
				type="button"
				size={showCopyLabel ? "sm" : "icon"}
				variant={showCopyLabel ? "outline" : "ghost"}
				className={showCopyLabel ? "mb-2 ml-auto flex w-fit" : "absolute top-2 right-2 size-7"}
				aria-label={t("common.copy")}
				onClick={copy}
			>
				{copied ? <Check className="size-4" /> : <Copy className="size-4" />}
				{showCopyLabel && t("common.copy")}
			</Button>
			<pre
				ref={contentRef}
				className={`bg-muted/60 overflow-x-auto rounded-md border p-4 font-mono text-xs leading-relaxed ${showCopyLabel ? "wrap-anywhere whitespace-pre-wrap" : ""}`}
				data-testid={testId}
			>
				{code}
			</pre>
		</div>
	);
}

export default function HomeView() {
	const { t } = useTranslation("guardrails");
	const { resolvedTheme } = useTheme();
	const { iconSrc } = useBranding(resolvedTheme === "dark");
	const base = getExampleBaseUrl();
	const snippets = quickstartSnippets(base);
	const openapiUrl = getEndpointUrl("/openapi.json");
	const skillPath = "/skills/openguardrails/SKILL.md";
	const skillUrl = getEndpointUrl(skillPath);
	const agentPrompt = t("home.agentPrompt", { skillUrl: `${base}${skillPath}`, gatewayUrl: base });

	const steps = [
		{ to: "/workspace/providers", icon: KeyRound, title: t("home.steps.providers"), desc: t("home.steps.providersDesc") },
		{ to: "/workspace/permissions", icon: Bot, title: t("permissions.title"), desc: t("permissions.description") },
		{ to: "/workspace/permissions/decisions", icon: History, title: t("permissions.decisions"), desc: t("permissions.decisionsHelp") },
		{ to: "/workspace/guardrails", icon: ShieldCheck, title: t("home.steps.policies"), desc: t("home.steps.policiesDesc") },
		{ to: "/workspace/guardrails/findings", icon: TriangleAlert, title: t("home.steps.findings"), desc: t("home.steps.findingsDesc") },
		{ to: "/workspace/logs", icon: ScrollText, title: t("home.steps.logs"), desc: t("home.steps.logsDesc") },
	] as const;

	return (
		<div className="mx-auto flex w-full max-w-6xl flex-col gap-8 py-2" data-testid="home-view">
			<section className="flex flex-col gap-4 sm:flex-row sm:items-center">
				<img src={iconSrc} alt="" className="size-14 object-contain" />
				<div className="flex flex-col gap-2">
					<h1 className="text-2xl font-semibold tracking-tight" data-testid="home-tagline">
						{t("home.tagline")}
					</h1>
					<p className="text-muted-foreground max-w-3xl text-sm">{t("home.intro")}</p>
				</div>
			</section>

			<section className="border-primary/30 bg-primary/5 flex flex-col gap-3 rounded-md border p-4" data-testid="home-agents">
				<div className="flex items-center gap-2">
					<Bot className="text-primary size-5" />
					<h2 className="font-medium">{t("home.agentsTitle")}</h2>
				</div>
				<p className="text-muted-foreground text-sm">{t("home.agentsBody")}</p>
				<div className="bg-background flex flex-col gap-3 rounded-md border p-3">
					<h3 className="text-sm font-medium">{t("home.agentPromptLabel")}</h3>
					<CodeBlock code={agentPrompt} testId="home-agent-prompt" showCopyLabel />
				</div>
				<div className="flex flex-wrap items-center gap-2">
					<Button asChild size="sm" variant="outline">
						<a href={skillUrl} target="_blank" rel="noopener noreferrer">
							{t("home.viewSkill")} <ArrowUpRight className="size-3" />
						</a>
					</Button>
					<Button asChild size="sm" variant="outline">
						<a href={openapiUrl} target="_blank" rel="noopener noreferrer">
							{t("home.openapi")} <code className="font-mono text-xs">/openapi.json</code>
							<ArrowUpRight className="size-3" />
						</a>
					</Button>
					<Badge variant="outline" className="font-mono">
						<Terminal />
						{"ogr --help" /* i18n-ignore: CLI command */}
					</Badge>
				</div>
			</section>

			<section className="flex flex-col gap-3">
				<div className="flex flex-col gap-1">
					<h2 className="text-lg font-medium">{t("home.quickstart")}</h2>
					<p className="text-muted-foreground text-sm">{t("home.quickstartBody")}</p>
				</div>
				<Tabs defaultValue="openai">
					<TabsList>
						<TabsTrigger value="openai">{t("home.openai")}</TabsTrigger>
						<TabsTrigger value="anthropic">{t("home.anthropic")}</TabsTrigger>
						<TabsTrigger value="claudeCode">{t("home.claudeCode")}</TabsTrigger>
						<TabsTrigger value="codex">{t("home.codex")}</TabsTrigger>
						<TabsTrigger value="curl">{t("home.curl")}</TabsTrigger>
					</TabsList>
					{(Object.keys(snippets) as (keyof typeof snippets)[]).map((key) => (
						<TabsContent key={key} value={key}>
							<CodeBlock code={snippets[key]} testId={`home-snippet-${key}`} />
						</TabsContent>
					))}
				</Tabs>
			</section>

			<section className="flex flex-col gap-3">
				<h2 className="text-lg font-medium">{t("home.nextSteps")}</h2>
				<div className="grid gap-2 sm:grid-cols-2 lg:grid-cols-3">
					{steps.map(({ to, icon: Icon, title, desc }) => (
						<Link key={to} to={to} className="hover:bg-accent/50 flex items-start gap-3 rounded-md border p-3 transition-colors">
							<Icon className="text-primary mt-0.5 size-5 shrink-0" />
							<div className="flex flex-col gap-0.5">
								<span className="text-sm font-medium">{title}</span>
								<span className="text-muted-foreground text-xs">{desc}</span>
							</div>
						</Link>
					))}
				</div>
				<div className="flex flex-wrap gap-2">
					<Button asChild size="sm" variant="ghost">
						<a href="https://openguardrails.com/docs" target="_blank" rel="noopener noreferrer">
							{t("home.docs")} <ArrowUpRight className="size-3" />
						</a>
					</Button>
					<Button asChild size="sm" variant="ghost">
						<a href="https://github.com/openguardrails/openguardrails" target="_blank" rel="noopener noreferrer">
							{t("home.github")} <ArrowUpRight className="size-3" />
						</a>
					</Button>
				</div>
			</section>
		</div>
	);
}
