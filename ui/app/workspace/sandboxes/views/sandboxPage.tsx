import { withBasePath } from "@/lib/utils/basePath";
import FullPageLoader from "@/components/fullPageLoader";
import { Button } from "@/components/ui/button";
import { Badge } from "@/components/ui/badge";
import { Input } from "@/components/ui/input";
import { Textarea } from "@/components/ui/textarea";
import { getErrorMessage } from "@/lib/store";
import {
	useGetSandboxOverviewQuery,
	useCreateSandboxMutation,
	useDestroySandboxMutation,
	useExecuteSandboxMutation,
	useSaveSandboxTemplateMutation,
	useDeleteSandboxTemplateMutation,
	useSaveSandboxLimitsMutation,
	useCheckSandboxRuntimeMutation,
	type Template,
	type Runtime,
	type Instance,
	type Overview,
} from "@/lib/store/apis/sandboxesApi";
import { RbacResource, RbacOperation, useRbac } from "@enterprise/lib";
import { Box, Network, Server, Terminal, Trash2 } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ConfirmDelete, EmptyState, LoadError, PageHeader } from "../../guardrails/views/shared";

const panel = "space-y-4 rounded-lg border bg-card p-5";
const row = "flex flex-wrap items-center gap-3";
const hint = "text-muted-foreground text-sm";
const label = "grid gap-1.5 text-sm font-medium";
const resources = (v: Template) => `${v.cpus} CPU · ${v.memory_mib} MiB`;
const date = (s: number) => new Date(s * 1000).toLocaleString();
type Props = { data: Overview };
const sections = {
	instances: ["titles.sandboxInstances", "sandbox.instancesHint"],
	templates: ["titles.sandboxTemplates", "sandbox.templatesHint"],
	runtimes: ["titles.sandboxRuntimes", "sandbox.runtimesHint"],
	network: ["titles.sandboxNetwork", "sandbox.networkHint"],
	settings: ["titles.sandboxSettings", "sandbox.settingsHint"],
} as const;

export function SandboxPage({ page }: { page: keyof typeof sections }) {
	const { t } = useTranslation("shell");
	const { currentData: data, error, refetch } = useGetSandboxOverviewQuery(undefined, { pollingInterval: page === "instances" ? 3500 : 0 });
	if (error) return <LoadError error={error} onRetry={refetch} />;
	if (!data) return <FullPageLoader />;
	const [title, description] = sections[page];
	return (
		<div className="space-y-5 px-4 py-5" data-testid={"sandbox-" + page}>
			<PageHeader title={t(title)} description={t(description)} />
			{!data.authenticated && (
				<p className={panel}>
					{t("managementAuth")}{" "}
					<a href={withBasePath("/workspace/config/security")} className="underline">
						{t("nav.security")}
					</a>
				</p>
			)}
			{data.authenticated && page === "instances" && <Instances data={data} />}
			{data.authenticated && page === "templates" && <Templates data={data} />}
			{data.authenticated && page === "settings" && <Settings key={JSON.stringify(data.settings)} data={data} />}
			{page === "runtimes" && data.runtimes.map((runtime) => <RuntimeCard key={runtime.kind} {...runtime} signedIn={data.authenticated} />)}
			{page === "network" && (
				<section className={panel}>
					<div className={row}>
						<Network className="size-4" />
						<h2 className="font-medium">{t("sandbox.offline")}</h2>
					</div>
					{data.runtimes.map(({ kind }) => (
						<div className="grid gap-2 border-t pt-4 sm:grid-cols-3" key={kind}>
							<strong className="text-sm">{t(`sandbox.${kind}`)}</strong>
							<p className="text-sm sm:col-span-2">{t(kind === "local" ? "sandbox.localNet" : "sandbox.kataNet")}</p>
						</div>
					))}
					<p className={hint}>{t("sandbox.noTrust")}</p>
				</section>
			)}
		</div>
	);
}

function RuntimeCard({ kind, enabled, signedIn }: { kind: Runtime; enabled: boolean; signedIn: boolean }) {
	const { t } = useTranslation("shell");
	const [check, state] = useCheckSandboxRuntimeMutation();
	return (
		<div className={panel}>
			<div className={row}>
				<Server className="size-4" />
				<h2 className="font-medium">{t(`sandbox.${kind}`)}</h2>
				<Badge variant="outline">{t(enabled ? "sandbox.enabled" : "sandbox.disabled")}</Badge>
				<Button
					variant="outline"
					size="sm"
					className="ml-auto"
					disabled={!enabled || !signedIn || state.isLoading}
					onClick={() => check(kind)}
				>
					{t("sandbox.check")}
				</Button>
			</div>
			<p className={hint}>{t(kind === "local" ? "sandbox.localHint" : "sandbox.kataHint")}</p>
			<code className="bg-muted block rounded p-3 text-sm break-all">
				OGR_SANDBOX_RUNTIMES={kind}
				{kind === "kata" && (
					<>
						<br />
						OGR_SANDBOX_KUBE_CONTEXT=…
						<br />
						OGR_SANDBOX_NAMESPACE=…
						<br />
						OGR_SANDBOX_RUNTIME_CLASS=kata
					</>
				)}
			</code>
			{state.isSuccess && (
				<p role="status" className="text-sm">
					{t("sandbox.passed")}
				</p>
			)}
			{!!state.error && (
				<p role="alert" className="text-destructive text-sm">
					{getErrorMessage(state.error)}
				</p>
			)}
		</div>
	);
}

function Instances({ data }: Props) {
	const { t } = useTranslation("shell");
	const canCreate = useRbac(RbacResource.Sandboxes, RbacOperation.Create);
	const canRun = useRbac(RbacResource.Sandboxes, RbacOperation.Update);
	const canDelete = useRbac(RbacResource.Sandboxes, RbacOperation.Delete);
	const [start, starting] = useCreateSandboxMutation();
	const [destroy, removing] = useDestroySandboxMutation();
	const [selection, select] = useState("");
	const [backend, setBackend] = useState("");
	const [active, open] = useState("");
	const [target, confirm] = useState<Instance>();
	const options = data.runtimes.filter((r) => r.enabled);
	const runtime = (options.find((r) => r.kind === backend) ?? options[0])?.kind;
	const template = (data.templates.find((t) => t.name === selection) ?? data.templates[0])?.name;
	const create = async () => {
		try {
			await start({ runtime, template }).unwrap();
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	const remove = async () => {
		if (!target) return;
		try {
			await destroy(target.id).unwrap();
		} catch (e) {
			toast.error(getErrorMessage(e));
		}
	};
	return (
		<>
			{data.authenticated &&
				canCreate &&
				(runtime ? (
					<section className={row + " items-end"}>
						<label className={label}>
							{t("nav.sandboxTemplates")}
							<select
								className="bg-background h-9 min-w-40 rounded-md border px-2"
								value={template}
								onChange={(e) => select(e.target.value)}
							>
								{data.templates.map((v) => (
									<option key={v.name} value={v.name}>
										{v.name} · {resources(v)}
									</option>
								))}
							</select>
						</label>
						<label className={label}>
							{t("nav.sandboxRuntimes")}
							<select className="bg-background h-9 rounded-md border px-2" value={runtime} onChange={(e) => setBackend(e.target.value)}>
								{options.map((r) => (
									<option key={r.kind} value={r.kind}>
										{t(`sandbox.${r.kind}`)}
									</option>
								))}
							</select>
						</label>
						<Button disabled={starting.isLoading || !template} onClick={create}>
							{t("sandbox.create")}
						</Button>
					</section>
				) : (
					<a href={withBasePath("/workspace/sandboxes/runtimes")} className="block text-sm underline">
						{t("sandbox.enable")}
					</a>
				))}
			{!data.instances.length && <EmptyState icon={<Box />} title={t("sandbox.empty")} hint={t("sandbox.ephemeral")} />}
			{data.instances.map((i) => (
				<section key={i.id} className={panel}>
					<div className={row}>
						<h2 className="font-medium">{i.template.name}</h2>
						<Badge variant={i.status.includes("failed") ? "destructive" : "secondary"}>{t(`sandbox.${i.status}`)}</Badge>
						<span className={hint}>
							{t(`sandbox.${i.runtime}`)} · {resources(i.template)}
						</span>
						<div className={row + " ml-auto"}>
							{canRun && i.owner === data.owner && (
								<Button
									variant="outline"
									size="sm"
									disabled={i.status !== "ready" && active !== i.id}
									aria-expanded={active === i.id}
									onClick={() => open(active === i.id ? "" : i.id)}
								>
									<Terminal />
									{t("sandbox.console")}
								</Button>
							)}
							{canDelete && (
								<Button
									size="sm"
									variant="outline"
									disabled={removing.isLoading || ["starting", "busy", "deleting"].includes(i.status)}
									onClick={() => confirm(i)}
								>
									<Trash2 />
									{t("sandbox.destroy")}
								</Button>
							)}
						</div>
					</div>
					<div className={hint + " break-all"}>
						{i.owner} · <code>{i.id}</code>
					</div>
					<dl className="grid gap-3 text-sm md:grid-cols-3">
						{(["created", "last_activity", "expires"] as const).map((k) => (
							<div key={k}>
								<dt className={hint}>{t(`sandbox.${k}`)}</dt>
								<dd>{date(i[k])}</dd>
							</div>
						))}
					</dl>
					{i.status.includes("failed") && <p className={hint}>{t("sandbox.failedHint")}</p>}
					{active === i.id && canRun && i.owner === data.owner && <Console instance={i} />}
				</section>
			))}
			<ConfirmDelete
				open={!!target}
				onOpenChange={(v) => {
					if (!v) confirm(undefined);
				}}
				title={t("sandbox.destroy")}
				body={target?.id + " · " + t("sandbox.ephemeral")}
				onConfirm={remove}
			/>
		</>
	);
}

function Console({ instance }: { instance: Instance }) {
	const { t } = useTranslation("shell");
	const [command, set] = useState("");
	const [run, { data, isLoading, error }] = useExecuteSandboxMutation();
	return (
		<div className="space-y-3 border-t pt-4">
			<label className={label}>
				{t("sandbox.command")}
				<Textarea
					className="font-mono"
					value={command}
					maxLength={16384}
					disabled={isLoading}
					placeholder={t("sandbox.command")}
					onChange={(e) => set(e.target.value)}
				/>
			</label>
			<div className={row}>
				<Button
					size="sm"
					disabled={!command.trim() || isLoading || instance.status !== "ready"}
					onClick={() => run({ id: instance.id, command })}
				>
					{t("sandbox.run")}
				</Button>
				<p className={hint}>{t("sandbox.execHint")}</p>
			</div>
			{!!error && (
				<p role="alert" className="text-destructive text-sm">
					{getErrorMessage(error)}
				</p>
			)}
			{data && (
				<div role="status">
					<p className={hint}>
						{t("sandbox.exit")} {data.exit_code} {data.truncated && t("sandbox.truncated")}
					</p>
					<pre className="bg-muted max-h-80 overflow-auto rounded-md p-3 text-xs whitespace-pre-wrap">
						{data.stdout}
						<span className="text-destructive">{data.stderr}</span>
					</pre>
				</div>
			)}
		</div>
	);
}

function Templates({ data }: Props) {
	const { t } = useTranslation("shell");
	const canSave = useRbac(RbacResource.SandboxConfig, RbacOperation.Update) && data.authenticated;
	const canDelete = useRbac(RbacResource.SandboxConfig, RbacOperation.Delete) && data.authenticated;
	const [draft, set] = useState<Template>();
	const [editing, edit] = useState(false);
	const [target, confirm] = useState("");
	const [save, saving] = useSaveSandboxTemplateMutation();
	const [remove, deleting] = useDeleteSandboxTemplateMutation();
	const duplicate = !editing && data.templates.some((v) => v.name === draft?.name);
	return (
		<>
			{canSave && !draft && (
				<Button
					onClick={() => {
						edit(false);
						set({ ...data.templates[0], name: "" });
					}}
				>
					{t("sandbox.add")}
				</Button>
			)}
			{canSave && draft && (
				<form
					className={panel}
					onSubmit={async (e) => {
						e.preventDefault();
						if (duplicate) return;
						try {
							await save(draft).unwrap();
							set(undefined);
							toast.success(t("sandbox.saved"));
						} catch (e) {
							toast.error(getErrorMessage(e));
						}
					}}
				>
					<label className={label}>
						{t("sandbox.name")}
						<Input
							required
							pattern="[a-z0-9\-]+"
							maxLength={48}
							disabled={editing}
							value={draft.name}
							onChange={(e) => set({ ...draft, name: e.target.value })}
						/>
					</label>
					{duplicate && <p className="text-destructive text-sm">{t("sandbox.duplicate")}</p>}
					<label className={label}>
						{t("sandbox.image")}
						<Input required value={draft.image} onChange={(e) => set({ ...draft, image: e.target.value })} />
					</label>
					<div className={row}>
						<label className={label}>
							CPU
							<Input
								type="number"
								required
								min={1}
								max={8}
								value={draft.cpus || ""}
								onChange={(e) => set({ ...draft, cpus: Number(e.target.value) })}
							/>
						</label>
						<label className={label}>
							{t("sandbox.memory")} (MiB)
							<Input
								type="number"
								required
								min={128}
								max={8192}
								value={draft.memory_mib || ""}
								onChange={(e) => set({ ...draft, memory_mib: Number(e.target.value) })}
							/>
						</label>
					</div>
					<div className={row}>
						<Button disabled={duplicate || saving.isLoading} type="submit">
							{t("sandbox.save")}
						</Button>
						<Button variant="outline" type="button" onClick={() => set(undefined)}>
							{t("sandbox.cancel")}
						</Button>
					</div>
				</form>
			)}
			{data.templates.map((v) => (
				<article key={v.name} className={panel}>
					<div className={row}>
						<h2 className="font-medium">{v.name}</h2>
						<span className={hint}>{resources(v)}</span>
						<div className={row + " ml-auto"}>
							{canSave && (
								<Button
									size="sm"
									variant="outline"
									disabled={!!draft}
									onClick={() => {
										edit(true);
										set(v);
									}}
								>
									{t("sandbox.edit")}
								</Button>
							)}
							{canDelete && (
								<Button
									variant="outline"
									size="sm"
									disabled={!!draft || data.templates.length === 1 || deleting.isLoading}
									onClick={() => confirm(v.name)}
								>
									{t("sandbox.delete")}
								</Button>
							)}
						</div>
					</div>
					<code className="text-xs break-all">{v.image}</code>
				</article>
			))}
			<ConfirmDelete
				open={!!target}
				onOpenChange={(v) => {
					if (!v) confirm("");
				}}
				title={t("sandbox.delete")}
				body={target}
				onConfirm={async () => {
					try {
						await remove(target).unwrap();
					} catch (e) {
						toast.error(getErrorMessage(e));
					}
				}}
			/>
		</>
	);
}

function Settings({ data }: Props) {
	const { t } = useTranslation("shell");
	const canSave = useRbac(RbacResource.SandboxConfig, RbacOperation.Update) && data.authenticated;
	const [draft, set] = useState(data.settings);
	const [save, state] = useSaveSandboxLimitsMutation();
	return (
		<form
			className={panel}
			onSubmit={async (e) => {
				e.preventDefault();
				try {
					await save(draft).unwrap();
					toast.success(t("sandbox.saved"));
				} catch (e) {
					toast.error(getErrorMessage(e));
				}
			}}
		>
			{(["max_instances", "lifetime_minutes", "idle_minutes"] as const).map((key) => (
				<label key={key} className="flex items-center justify-between gap-4 text-sm">
					{t(`sandbox.${key}`)}
					<Input
						className="w-32"
						type="number"
						disabled={!canSave}
						min={key === "idle_minutes" ? 0 : 1}
						required
						max={key === "max_instances" ? 64 : key === "idle_minutes" ? draft.lifetime_minutes : 1440}
						value={Number.isNaN(draft[key]) ? "" : draft[key]}
						onChange={(e) => set({ ...draft, [key]: e.target.valueAsNumber })}
					/>
				</label>
			))}
			<p className={hint}>{t("sandbox.idleHint")}</p>
			{canSave && (
				<Button disabled={state.isLoading || JSON.stringify(draft) === JSON.stringify(data.settings)} type="submit">
					{t("sandbox.save")}
				</Button>
			)}
		</form>
	);
}
