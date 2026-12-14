import { withBasePath } from "@/lib/utils/basePath";

export interface EdgeAppInfo {
	key: string;
	name: string;
	icon?: string;
}

const img = (file: string) => withBasePath(`/images/${file}`);

/** Apps the agent recognizes. Any other process is keyed by its executable name. */
export const EDGE_APPS: EdgeAppInfo[] = [
	{ key: "claude-code", name: "Claude Code", icon: img("claude-code.png") },
	{ key: "claude-desktop", name: "Claude Desktop", icon: img("claude-desktop.png") },
	{ key: "codex-cli", name: "Codex CLI", icon: img("codex.png") },
	{ key: "codex-desktop", name: "Codex Desktop", icon: img("codex.png") },
	{ key: "chatgpt-desktop", name: "ChatGPT Desktop", icon: img("openai.png") },
	{ key: "chatgpt-web", name: "ChatGPT Web", icon: img("openai.png") },
	{ key: "claude-web", name: "Claude Web", icon: img("claude-desktop.png") },
	{ key: "cursor", name: "Cursor", icon: img("cursor.png") },
	{ key: "opencode", name: "OpenCode", icon: img("opencode.png") },
	{ key: "antigravity-cli", name: "Antigravity CLI", icon: img("harness/antigravity.svg") },
	{ key: "antigravity-desktop", name: "Antigravity Desktop", icon: img("harness/antigravity.svg") },
	{ key: "gemini-cli", name: "Gemini CLI", icon: img("gemini-cli.png") },
	{ key: "qwen-code", name: "Qwen Code" },
	{ key: "windsurf", name: "Windsurf", icon: img("windsurf.png") },
	{ key: "hermes", name: "Hermes" },
	{ key: "openclaw", name: "OpenClaw" },
	{ key: "dsh", name: "DeepSeek Harness" },
];

const BY_KEY = new Map(EDGE_APPS.map((a) => [a.key, a]));

export const edgeApp = (key: string): EdgeAppInfo => BY_KEY.get(key) ?? { key, name: key };

export const EDGE_PLATFORMS = [
	{ key: "macos", name: "macOS", icon: img("mac.png") },
	{ key: "windows", name: "Windows", icon: img("windows.png") },
	{ key: "linux", name: "Linux", icon: img("linux.png") },
];
