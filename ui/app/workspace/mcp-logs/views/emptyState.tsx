import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { CodeEditor } from "@/components/ui/codeEditor";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { getExampleBaseUrl } from "@/lib/utils/port";
import { useCopyToClipboard } from "@/hooks/useCopyToClipboard";
import { AlertTriangle, Copy } from "lucide-react";
import { useMemo, useState } from "react";
import { useTranslation } from "react-i18next";

type Language = "python" | "typescript";

type Examples = {
	manual: {
		[L in Language]: string;
	};
	agentMode: {
		[L in Language]: string;
	};
};

// Common editor options to reduce duplication
const EditorOptions = {
	scrollBeyondLastLine: false,
	minimap: { enabled: false },
	lineNumbers: "off",
	folding: false,
	lineDecorationsWidth: 0,
	lineNumbersMinChars: 0,
	glyphMargin: false,
} as const;

interface CodeBlockProps {
	code: string;
	language: string;
	onLanguageChange?: (language: string) => void;
	showLanguageSelect?: boolean;
	readonly?: boolean;
}

function CodeBlock({ code, language, onLanguageChange, showLanguageSelect = false, readonly = true }: CodeBlockProps) {
	const { t } = useTranslation("observability");
	const { copy: copyToClipboard } = useCopyToClipboard();

	return (
		<div className="relative">
			<div className="absolute top-4 right-4 z-10 flex items-center gap-2">
				{showLanguageSelect && onLanguageChange && (
					<Select value={language} onValueChange={onLanguageChange}>
						<SelectTrigger className="h-8 w-fit text-xs" aria-label={t("logs.empty.codeLanguage")}>
							<SelectValue />
						</SelectTrigger>
						<SelectContent>
							<SelectItem className="text-xs" value="python">
								{/* i18n-ignore: programming language name */}
								Python
							</SelectItem>
							<SelectItem className="text-xs" value="typescript">
								{/* i18n-ignore: programming language name */}
								TypeScript
							</SelectItem>
						</SelectContent>
					</Select>
				)}
				<Button variant="ghost" size="icon" onClick={() => copyToClipboard(code)} aria-label={t("mcpLogs.copyToClipboard")}>
					<Copy className="size-4" />
				</Button>
			</div>
			<CodeEditor className="w-full" code={code} lang={language} readonly={readonly} height={300} fontSize={14} options={EditorOptions} />
		</div>
	);
}

interface MCPEmptyStateProps {
	error?: string | null;
	statusIndicator?: React.ReactNode;
}

export function MCPEmptyState({ error, statusIndicator }: MCPEmptyStateProps) {
	const { t } = useTranslation("observability");
	const [language, setLanguage] = useState<Language>("python");

	// Generate examples dynamically using the port utility
	const examples: Examples = useMemo(() => {
		const baseUrl = getExampleBaseUrl();

		return {
			manual: {
				python: `import os

import openai
import requests

virtual_key = os.environ["OGR_VIRTUAL_KEY"]
client = openai.OpenAI(base_url="${baseUrl}/openai", api_key=virtual_key)
messages = [{"role": "user", "content": "List Python files in the configured MCP project directory."}]

for _ in range(10):
    response = client.chat.completions.create(model="gpt-4o", messages=messages)
    message = response.choices[0].message
    if not message.tool_calls:
        print(message.content)
        break

    calls = [call.model_dump(exclude_none=True) for call in message.tool_calls]
    messages.append({"role": "assistant", "content": message.content, "tool_calls": calls})

    # Collect a result for every call before asking the model again.
    for call in calls:
        name = call["function"]["name"]
        arguments = call["function"]["arguments"]
        if input(f"Run {name} with {arguments}? [y/N] ").strip().lower() != "y":
            messages.append({"role": "tool", "tool_call_id": call["id"], "content": "Denied by user."})
            continue
        result = requests.post(
            "${baseUrl}/v1/mcp/tool/execute",
            headers={"x-ogr-vk": virtual_key},
            json=call,
            timeout=30,
        )
        result.raise_for_status()
        messages.append(result.json())
else:
    raise RuntimeError("Model turn limit reached")`,
				typescript: `import OpenAI from "openai";
import { createInterface } from "node:readline/promises";

const virtualKey = process.env.OGR_VIRTUAL_KEY;
if (!virtualKey) throw new Error("Set OGR_VIRTUAL_KEY first");

const client = new OpenAI({ baseURL: "${baseUrl}/openai", apiKey: virtualKey });
const messages: OpenAI.Chat.Completions.ChatCompletionMessageParam[] = [
  { role: "user", content: "List Python files in the configured MCP project directory." },
];
const terminal = createInterface({ input: process.stdin, output: process.stdout });

async function run() {
  for (let turn = 0; turn < 10; turn++) {
    const response = await client.chat.completions.create({ model: "gpt-4o", messages });
    const message = response.choices[0].message;
    if (!message.tool_calls?.length) {
      console.log(message.content);
      return;
    }

    messages.push({ role: "assistant", content: message.content, tool_calls: message.tool_calls });

    // Collect a result for every call before asking the model again.
    for (const call of message.tool_calls) {
      if (call.type !== "function") throw new Error("Expected an MCP function call");
      const answer = await terminal.question(
        "Run " + call.function.name + " with " + call.function.arguments + "? [y/N] ",
      );
      if (answer.trim().toLowerCase() !== "y") {
        messages.push({ role: "tool", tool_call_id: call.id, content: "Denied by user." });
        continue;
      }
      const result = await fetch("${baseUrl}/v1/mcp/tool/execute", {
        method: "POST",
        headers: { "Content-Type": "application/json", "x-ogr-vk": virtualKey! },
        body: JSON.stringify(call),
        signal: AbortSignal.timeout(30_000),
      });
      if (!result.ok) throw new Error("MCP tool execution failed: HTTP " + result.status);
      messages.push(await result.json());
    }
  }
  throw new Error("Model turn limit reached");
}

try {
  await run();
} finally {
  terminal.close();
}`,
			},
			agentMode: {
				python: `import os

import openai

client = openai.OpenAI(
    base_url="${baseUrl}/openai",
    api_key=os.environ["OGR_VIRTUAL_KEY"],
)

# Add the filesystem server in MCP Gateway and allow its read-only tools
# for auto-execution. The MCP server reads its configured directory.
# With stdio, that directory must be accessible to the gateway process
# (mount it if containerized). With remote MCP, it is on the remote server.
# One SDK call lets the gateway run approved tools and send results to the model.
response = client.chat.completions.create(
    model="gpt-4o",
    messages=[{
        "role": "user",
        "content": "List Python files in the configured MCP project directory and summarize their purpose.",
    }],
)
message = response.choices[0].message
if message.tool_calls:
    print("Pending tool calls:", [call.function.name for call in message.tool_calls])
elif message.content:
    print(message.content)`,
				typescript: `import OpenAI from "openai";

const virtualKey = process.env.OGR_VIRTUAL_KEY;
if (!virtualKey) throw new Error("Set OGR_VIRTUAL_KEY first");
const client = new OpenAI({ baseURL: "${baseUrl}/openai", apiKey: virtualKey });

// Add the filesystem server in MCP Gateway and allow its read-only tools
// for auto-execution. The MCP server reads its configured directory.
// With stdio, that directory must be accessible to the gateway process
// (mount it if containerized). With remote MCP, it is on the remote server.
// One SDK call lets the gateway run approved tools and send results to the model.
const response = await client.chat.completions.create({
  model: "gpt-4o",
  messages: [{
    role: "user",
    content: "List Python files in the configured MCP project directory and summarize their purpose.",
  }],
});
const message = response.choices[0].message;
if (message.tool_calls?.length) {
  console.log("Pending tool calls:", message.tool_calls.map(call => call.id));
} else if (message.content) {
  console.log(message.content);
}`,
			},
		};
	}, []);

	const isUnexpectedError = error && error.includes(t("mcpLogs.empty.unexpectedError"));

	return (
		<div className="dark:bg-card flex w-full flex-col items-center justify-center space-y-8 bg-white">
			{error && (
				<Alert>
					<AlertTriangle className="h-4 w-4" />
					<AlertDescription>{isUnexpectedError ? t("mcpLogs.empty.logStoreNotConfigured") : error}</AlertDescription>
				</Alert>
			)}

			<div className="w-full space-y-6">
				<div className="flex flex-row items-center gap-2">
					<div>
						<h3 className="text-lg font-semibold">{t("mcpLogs.empty.title")}</h3>
						<p className="text-muted-foreground text-sm">{t("mcpLogs.empty.subtitle")}</p>
					</div>
					<div className="ml-auto">{statusIndicator}</div>
				</div>

				<Tabs defaultValue="manual" className="w-full rounded-lg border">
					<TabsList className="flex h-10 w-full justify-start rounded-t-lg rounded-b-none">
						<TabsTrigger value="manual">{t("mcpLogs.empty.manualTab")}</TabsTrigger>
						<TabsTrigger value="agent">{t("mcpLogs.empty.agentTab")}</TabsTrigger>
					</TabsList>

					<TabsContent value="manual" className="px-4">
						<div className="text-muted-foreground mb-3 text-sm">
							<p>{t("mcpLogs.empty.manualDesc")}</p>
						</div>
						<CodeBlock
							code={examples.manual[language]}
							language={language}
							onLanguageChange={(newLang) => setLanguage(newLang as Language)}
							showLanguageSelect
						/>
					</TabsContent>

					<TabsContent value="agent" className="px-4">
						<div className="text-muted-foreground mb-3 text-sm">
							<p>{t("mcpLogs.empty.agentDesc")}</p>
						</div>
						<CodeBlock
							code={examples.agentMode[language]}
							language={language}
							onLanguageChange={(newLang) => setLanguage(newLang as Language)}
							showLanguageSelect
						/>
					</TabsContent>
				</Tabs>

				<div className="bg-muted/50 rounded-lg border p-4">
					<h4 className="mb-2 text-sm font-semibold">{t("mcpLogs.empty.prerequisites")}</h4>
					<ul className="text-muted-foreground space-y-1 text-sm">
						<li className="flex items-start gap-2">
							<span className="text-primary">1.</span>
							<span>{t("mcpLogs.empty.prereq1")}</span>
						</li>
						<li className="flex items-start gap-2">
							<span className="text-primary">2.</span>
							<span>
								{t("mcpLogs.empty.prereq2Prefix")} <code className="bg-muted rounded px-1">tools_to_execute</code>{" "}
								{t("mcpLogs.empty.prereq2Suffix")}
							</span>
						</li>
						<li className="flex items-start gap-2">
							<span className="text-primary">3.</span>
							<span>
								{t("mcpLogs.empty.prereq3Prefix")} <code className="bg-muted rounded px-1">tools_to_auto_execute</code>{" "}
								{t("mcpLogs.empty.prereq3Suffix")}
							</span>
						</li>
					</ul>
				</div>
			</div>
		</div>
	);
}