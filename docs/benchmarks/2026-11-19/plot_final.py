"""README gateway benchmark: ranking charts + markdown tables from results-final/runs.jsonl.

usage: plot_final.py <runs.jsonl> <out_dir>
"""
import json, re, statistics as st, sys, pathlib
import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.ticker import FuncFormatter

src, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)
rows = [json.loads(l) for l in src.read_text().splitlines()]

GW = {  # name -> (label, version, color)
    "ogr-refresh": ("OpenGuardrails", "main @ 4fdf2ec", "#16856b"),
    "agentgateway": ("agentgateway", "1.7.0", "#2877c8"),
    "higress226": ("Higress", "2.2.6 + AI Proxy 2.0.4", "#8b48c9"),
    "bifrost": ("Bifrost", "2.4.0", "#dc8a24"),
    "portkey-configured": ("Portkey", "1.15.2", "#7a8793"),
    "obot": ("Obot", "0.28.1", "#538ba4"),
    "litellm": ("LiteLLM", "1.109.1", "#cf4d59"),
}


def cpu_per_req(r):
    if not r.get("cgroup_before"):
        return None
    g = lambda s: int(re.search(r"usage_usec (\d+)", s).group(1))
    return (g(r["cgroup_after"]["cpu.stat"]) - g(r["cgroup_before"]["cpu.stat"])) / max(r["total"], 1)


def agg(name, scenario):
    rs = [r for r in rows if r["name"] == name and r["scenario"] == scenario]
    m = lambda f: st.mean(f(r) for r in rs)
    d = dict(
        n=len(rs),
        rps=m(lambda r: r["success_rps"]),
        rps_min=min(r["success_rps"] for r in rs),
        rps_max=max(r["success_rps"] for r in rs),
        p50=m(lambda r: r["latency_ms"]["p50"]),
        p99=m(lambda r: r["latency_ms"]["p99"]),
        err=sum(r["total"] - r["success"] for r in rs),
        total=sum(r["total"] for r in rs),
    )
    if scenario == "stream":
        d["ttft50"] = m(lambda r: r["ttft_steady_ms"]["p50"])
        d["ttft99"] = m(lambda r: r["ttft_steady_ms"]["p99"])
    if name != "direct":
        d["cpu"] = m(cpu_per_req)
    return d


plt.rcParams.update({
    "font.family": ["Avenir Next", "Helvetica", "DejaVu Sans"],
    "font.size": 11, "axes.spines.top": False, "axes.spines.right": False,
})


def chart(scenario, title, note, fname):
    data = sorted(((n, agg(n, scenario)) for n in GW), key=lambda x: -x[1]["rps"])
    fig, ax = plt.subplots(figsize=(9, 4.4))
    vals = [d["rps"] for _, d in data]
    top = max(vals)
    ax.barh(range(len(data)), vals, color=[GW[n][2] for n, _ in data], height=0.6)
    ax.errorbar(vals, range(len(data)),
                xerr=[[d["rps"] - d["rps_min"] for _, d in data], [d["rps_max"] - d["rps"] for _, d in data]],
                fmt="none", ecolor="#17253a", elinewidth=0.9, capsize=3, alpha=0.55)
    ax.set_yticks(range(len(data)), [f"{i + 1}. {GW[n][0]}" + ("" if n == "ogr-refresh" else f" {GW[n][1].split(' ')[0]}") for i, (n, _) in enumerate(data)])
    ax.invert_yaxis()
    ax.set_xlim(0, top * 1.22)
    ax.set_axisbelow(True)
    ax.grid(axis="x", alpha=0.2)
    ax.set_title(title, pad=14, fontweight="bold")
    ax.set_xlabel("Successful requests per second (RPS, higher is better)")
    ax.xaxis.set_major_formatter(FuncFormatter(lambda v, _: f"{v / 1000:g}k" if v >= 1000 else f"{v:g}"))
    for i, (_, d) in enumerate(data):
        ax.text(d["rps_max"] + top * 0.015, i, f"{d['rps']:,.0f}", va="center", color="#17253a")
    fig.tight_layout(rect=(0, 0.07, 1, 1))
    fig.text(0.5, 0.02, note, ha="center", fontsize=9, color="#586777")
    fig.savefig(out / fname, dpi=180, facecolor="white")
    plt.close(fig)
    return data


inst = chart("instant", "Non-streaming throughput",
             "64 concurrent clients, 30 s sustained, mean of 3 interleaved rounds (whiskers: min–max).",
             "gateway-throughput.png")
sse = chart("stream", "SSE streaming throughput",
            "1,024 concurrent streams, 15 s sustained, mean of 3 interleaved rounds (whiskers: min–max).",
            "gateway-sse.png")
di, ds = agg("direct", "instant"), agg("direct", "stream")


def gw(n):
    return f"{GW[n][0]} {GW[n][1]}"


def errs(d):
    return "0" if d["err"] == 0 else f"{d['err']:,} ({d['err'] / d['total']:.1%})"


md = ["| # | Gateway (version) | RPS | Latency P50 | Latency P99 | Gateway CPU / req | Errors |",
      "|---|---|---:|---:|---:|---:|---:|"]
for i, (n, d) in enumerate(inst):
    md.append(f"| {i + 1} | {gw(n)} | {d['rps']:,.0f} | {d['p50']:.1f} ms | {d['p99']:.1f} ms | {d['cpu']:,.0f} µs | {errs(d)} |")
md.append("")
md.append(f"<sub>Reference, no gateway (client → mock upstream directly): {di['rps']:,.0f} RPS, P50 {di['p50']:.1f} ms, P99 {di['p99']:.1f} ms. Not ranked.</sub>")
md.append("")
md.append("| # | Gateway (version) | RPS | TTFT P50 | TTFT P99 | End-to-end P99 | Gateway CPU / req | Errors |")
md.append("|---|---|---:|---:|---:|---:|---:|---:|")
for i, (n, d) in enumerate(sse):
    md.append(f"| {i + 1} | {gw(n)} | {d['rps']:,.0f} | {d['ttft50']:.1f} ms | {d['ttft99']:.1f} ms | {d['p99']:.1f} ms | {d['cpu']:,.0f} µs | {errs(d)} |")
md.append("")
md.append(f"<sub>Reference, no gateway: {ds['rps']:,.0f} RPS, TTFT P50 {ds['ttft50']:.1f} ms / P99 {ds['ttft99']:.1f} ms, end-to-end P99 {ds['p99']:.1f} ms. Not ranked.</sub>")
(out / "tables.md").write_text("\n".join(md) + "\n")
print("\n".join(md))
print({n: [round(r["success_rps"]) for r in rows if r["name"] == n and r["scenario"] == "stream"] for n in list(GW) + ["direct"]})
print({n: [round(r["success_rps"]) for r in rows if r["name"] == n and r["scenario"] == "instant"] for n in list(GW) + ["direct"]})
