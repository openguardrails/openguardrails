#!/usr/bin/env python3
"""Track what OGR has taken from its upstreams (Bifrost, vLLM Semantic Router). See upstream/README.md.

  upstream.py [-u bifrost|vllm-sr] COMMAND   (default: bifrost)

  upstream.py check              newest upstream release vs. the lock (exit 1: behind; no clone needed)
  upstream.py fetch              fetch upstream into references/bifrost (clones it when missing)
  upstream.py triage [TAG]       add every commit in base..TAG to the ledger (default: newest release)
  upstream.py list [STATUS]      ledger rows, grouped by area (default: todo)
  upstream.py set STATUS SHA...  record a decision [--note TEXT] [--ours COMMIT]
  upstream.py contract           API operations and config keys changed between base and target
  upstream.py ui                 (bifrost only) which files would conflict when merging upstream's ui/ into HEAD
  upstream.py ui-vendor          commit the target's ui/ to the local branch vendor/bifrost-ui
  upstream.py ui-merge           ui-vendor, then start merging it into the current branch
  upstream.py verify             check the lock and ledger are consistent (exit 1 when not)
  upstream.py advance            make target the new base (refused while rows are todo)
"""
import argparse
import collections
import fnmatch
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
# One profile per upstream. The files of every profile have the same format.
PROFILES = {
    "bifrost": dict(
        dir="references/bifrost", lock="upstream/bifrost.lock", ledger="upstream/ledger.tsv",
        scope="upstream/scope.tsv", tags="transports/v*", tag_re=r"transports/v(\d+)\.(\d+)\.(\d+)",
        release_rx=r"(bump core to|update dependencies --skip-ci|regenerate openapi)",
        clone=(), ui=True, contract=True),
    "vllm-sr": dict(
        dir="references/vllm-sr", lock="upstream/vllm-sr.lock", ledger="upstream/ledger-vllm-sr.tsv",
        scope="upstream/scope-vllm-sr.tsv", tags="v*", tag_re=r"v(\d+)\.(\d+)\.(\d+)",
        release_rx=r"(^chore\([^)]*\): release v|^Bump |\bbump version\b)",
        # Blobless and sparse: the repository carries models, a website and training data.
        clone=("--filter=blob:none", "--sparse"),
        sparse=("src/semantic-router", "config", "docs"), tag_off_main=True, ui=False, contract=False),
}
P = PROFILES["bifrost"]
UP = LOCK = LEDGER = SCOPE = None
VENDOR = "vendor/bifrost-ui"


def use(name):
    global P, UP, LOCK, LEDGER, SCOPE
    if name not in PROFILES:
        die(f"unknown upstream {name!r}; one of {', '.join(PROFILES)}")
    P = PROFILES[name]
    UP, LOCK, LEDGER, SCOPE = (ROOT / P[k] for k in ("dir", "lock", "ledger", "scope"))


def need(feature):
    if not P[feature]:
        die(f"`{feature}` is only for bifrost")
STATUSES = ("todo", "ported", "na", "deferred", "rejected")
COLS = ("sha", "date", "status", "area", "subject", "ours", "note")


def die(msg):
    sys.exit(f"upstream: {msg}")


def run(*cmd, cwd=None, check=True, **kw):
    r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, **kw)
    if check and r.returncode:
        die(f"{' '.join(map(str, cmd))}: {r.stderr.strip()}")
    return r


def up(*a, **kw):
    if not UP.exists():
        die(f"{P['dir']} is missing; run `upstream.py fetch`")
    return run("git", "-C", str(UP), *a, **kw).stdout


def git(*a, **kw):
    return run("git", "-C", str(ROOT), *a, **kw).stdout


def load_lock():
    return json.loads(LOCK.read_text())


def save_lock(lock):
    LOCK.write_text(json.dumps(lock, indent=2, ensure_ascii=False) + "\n")


def load_ledger():
    if not LEDGER.exists():
        return []
    rows = []
    for n, line in enumerate(LEDGER.read_text().splitlines()[1:], 2):
        f = line.split("\t")
        if len(f) != len(COLS):
            die(f"{LEDGER.name}:{n}: {len(f)} columns, expected {len(COLS)}")
        rows.append(dict(zip(COLS, f)))
    return rows


def save_ledger(rows):
    clean = lambda s: re.sub(r"\s+", " ", s).strip()
    lines = ["\t".join(COLS)] + ["\t".join(clean(r[c]) for c in COLS) for r in rows]
    LEDGER.write_text("\n".join(lines) + "\n")


def load_scope():
    out = []
    for line in SCOPE.read_text().splitlines():
        if line and not line.startswith("#"):
            out.append(tuple(line.split("\t")[:3]))  # a 4th column is a note for people
    return out


def classify(files, subject, scope):
    """(status, area, note) proposed for a commit from the files it touches."""
    if re.search(P["release_rx"], subject):
        return "na", "release", "auto: version bump / generated file"
    hits = []
    for f in files:
        for pat, cls, area in scope:
            if fnmatch.fnmatchcase(f, pat):
                hits.append((cls, area))
                break
    ours = collections.Counter(a for c, a in hits if c == "ours")
    if ours:
        return "todo", ",".join(sorted(ours)), ""
    missing = sorted({a for c, a in hits if c == "na"})
    if missing:
        return "na", missing[0], "auto: " + ", ".join(missing)
    areas = sorted({a for _, a in hits})
    return "na", ",".join(areas) or "empty", "auto: only " + (", ".join(areas) or "empty commit")


def newest_tag(lock):
    out = run("git", "ls-remote", "--tags", "--refs", lock["repo"], f"refs/tags/{P['tags']}").stdout
    tags = re.findall(rf"refs/tags/({P['tag_re']})$", out, re.M)
    if not tags:
        die(f"no {P['tags']} release tags found upstream")
    return max(tags, key=lambda t: tuple(map(int, t[1:])))[0]


def version(tag):
    return tuple(map(int, re.findall(r"\d+", tag.rsplit("/", 1)[-1])))


def target(lock):
    if not lock["target"]:
        die("no target; run `upstream.py triage` first")
    return lock["target"]


def cmd_check(_):
    lock = load_lock()
    new = newest_tag(lock)
    cur = lock["target"] or lock["base"]
    # A base pinned to a commit between releases counts as the release before it.
    have = cur.get("tag") or cur.get("after_tag")
    print(f"newest upstream release: {new}\ntracked: {have or 'none'}")
    if not have or version(new) > version(have):
        print("BEHIND")
        sys.exit(1)


def cmd_fetch(_):
    if not UP.exists():
        run("git", "clone", "--quiet", *P["clone"], load_lock()["repo"], str(UP))
        if P.get("sparse"):
            up("sparse-checkout", "set", *P["sparse"])
    up("fetch", "--quiet", "--tags", "origin")
    print("fetched")


def cmd_triage(a):
    lock = load_lock()
    tag = a.tag or newest_tag(lock)
    commit = up("rev-parse", f"{tag}^{{commit}}").strip()
    base = lock["base"]["commit"]
    anc = lambda c: not run("git", "-C", str(UP), "merge-base", "--is-ancestor", c, commit, check=False).returncode
    # vllm-sr tags a release commit on top of main that main never merges back:
    # a base on such a commit is fine when its parent is an ancestor.
    if not anc(base) and not (P.get("tag_off_main") and anc(f"{base}^")):
        die(f"base {base[:9]} is not an ancestor of {tag}")
    rows = load_ledger()
    known = {r["sha"] for r in rows}
    scope = load_scope()
    raw = up("log", "--no-merges", "--reverse", "--name-only", "--date=short", "--abbrev=12",
             "--format=%x01%h%x02%ad%x02%s", f"{base}..{commit}")
    added = collections.Counter()
    for block in raw.split("\x01")[1:]:
        head, _, files = block.partition("\n")
        sha, date, subject = head.split("\x02")
        if sha in known:
            continue
        status, area, note = classify([f for f in files.splitlines() if f], subject, scope)
        rows.append(dict(sha=sha, date=date, status=status, area=area, subject=subject, ours="", note=note))
        added[status] += 1
    if re.fullmatch(P["tag_re"], tag):
        lock["target"] = {"commit": commit, "tag": tag}
    else:  # a branch (e.g. origin/main between releases): not a release
        cur = lock["base"]
        lock["target"] = {"commit": commit, "tag": None, "ref": tag, "after_tag": cur.get("tag") or cur.get("after_tag")}
    save_ledger(rows)
    save_lock(lock)
    print(f"target {tag} ({commit[:12]}): added {sum(added.values())} rows {dict(added)}")


def cmd_list(a):
    rows = load_ledger()
    if a.status not in STATUSES:
        die(f"status must be one of {', '.join(STATUSES)}")
    groups = collections.defaultdict(list)
    for r in rows:
        if r["status"] == a.status:
            groups[r["area"]].append(r)
    for area in sorted(groups):
        print(f"\n## {area}")
        for r in groups[area]:
            print(f"{r['sha']} {r['date']} {r['subject']}" + (f"  [{r['note']}]" if r["note"] else ""))
    print("\n" + " ".join(f"{s}={sum(r['status'] == s for r in rows)}" for s in STATUSES))


def cmd_set(a):
    if a.status not in STATUSES:
        die(f"status must be one of {', '.join(STATUSES)}")
    if a.status in ("na", "deferred", "rejected") and not a.note:
        die(f"{a.status} needs --note with the reason")
    rows = load_ledger()
    for sha in a.sha:
        m = [r for r in rows if len(sha) >= 7 and (r["sha"].startswith(sha) or sha.startswith(r["sha"]))]
        if len(m) != 1:
            die(f"{sha}: {len(m)} ledger rows match")
        m[0]["status"] = a.status
        if a.note is not None:
            m[0]["note"] = a.note
        if a.ours is not None:
            m[0]["ours"] = a.ours
    save_ledger(rows)
    print(f"{len(a.sha)} row(s) -> {a.status}")


METHODS = {"get", "post", "put", "patch", "delete"}


def operations(spec):
    return {(p, m) for p, v in spec["paths"].items() for m in v if m in METHODS}


def schema_keys(d, pre="", out=None):
    out = set() if out is None else out
    if isinstance(d, dict):
        for k, v in d.get("properties", {}).items():
            out.add(f"{pre}.{k}")
            schema_keys(v, f"{pre}.{k}", out)
        for k in ("$defs", "definitions"):
            for n, v in d.get(k, {}).items():
                schema_keys(v, f"#{n}", out)
        schema_keys(d.get("items"), pre + "[]", out)
        for k in ("oneOf", "anyOf", "allOf"):
            for v in d.get(k, []):
                schema_keys(v, pre, out)
    return out


def cmd_contract(_):
    need("contract")
    lock = load_lock()
    b, t = lock["base"]["commit"], target(lock)["commit"]
    show = lambda ref, path: json.loads(up("show", f"{ref}:{path}"))
    api, cfg = "docs/openapi/openapi.json", "transports/config.schema.json"
    ours = operations(json.loads((ROOT / api).read_text()))
    ob, ot = operations(show(b, api)), operations(show(t, api))
    kb, kt = schema_keys(show(b, cfg)), schema_keys(show(t, cfg))
    for title, items in (
        ("API operations added", [f"{m.upper()} {p}" + (" (have)" if (p, m) in ours else "") for p, m in sorted(ot - ob)]),
        ("API operations removed", [f"{m.upper()} {p}" + (" (we still serve it)" if (p, m) in ours else "") for p, m in sorted(ob - ot)]),
        ("config keys added", sorted(kt - kb)),
        ("config keys removed", sorted(kb - kt)),
    ):
        print(f"\n## {title}: {len(items)}")
        print("\n".join(items))


# Upstream's names -> ours, in order. Applied to both sides of a UI merge, so
# only real changes can conflict and new upstream text arrives rebranded.
BRAND = [(re.compile(a), b) for a, b in (
    (r"https?://docs\.getbifrost\.(ai|io)", "https://openguardrails.com/docs"),
    (r"https?://(www\.)?getmaxim\.ai/bifrost/docs", "https://openguardrails.com/docs"),
    (r"https?://(www\.)?getbifrost\.ai", "https://openguardrails.com"),
    (r"@maximhq/bifrost-ui", "@openguardrails/console"),
    (r"maximhq/bifrost", "openguardrails/openguardrails"),
    (r"bifrost_alb_", "\0alb"),  # AWS load balancer attribute prefix; kept
    (r"X-Bifrost-", "X-OGR-"),
    (r"\b(x|X)-(bf|BF)-", r"\1-ogr-"),
    (r"\bsk-bf\b", "sk-ogr"),
    (r"BIFROST", "OGR"),
    (r"Bifrost", "OpenGuardrails"),
    (r"bifrost", "ogr"),
    ("\0alb", "bifrost_alb_"),
)]


def rebrand(text):
    for rx, new in BRAND:
        text = rx.sub(new, text)
    return text


def rebranded_tree(rev):
    """Tree of `rev` with the file names and text files under ui/ rebranded."""
    with tempfile.TemporaryDirectory() as d:
        env = {**os.environ, "GIT_INDEX_FILE": os.path.join(d, "index")}
        run("git", "-C", str(ROOT), "read-tree", rev, env=env)
        info = []
        for line in git("ls-tree", "-r", f"{rev}:ui").splitlines():
            meta, path = line.split("\t")
            mode, _, blob = meta.split()
            raw = subprocess.run(["git", "-C", str(ROOT), "cat-file", "blob", blob], capture_output=True, check=True).stdout
            new = blob if b"\0" in raw or not re.search(rb"bifrost|maximhq|getmaxim|-bf\b", raw, re.I) else subprocess.run(["git", "-C", str(ROOT), "hash-object", "-w", "--stdin"], capture_output=True, check=True,
                                 input=rebrand(raw.decode()).encode()).stdout.decode().strip()
            if (new, rebrand(path)) != (blob, path):
                info.append(f"0 {'0' * 40}\tui/{path}\n{mode} {new}\tui/{rebrand(path)}\n")
        run("git", "-C", str(ROOT), "update-index", "--index-info", input="".join(info), env=env)
        return run("git", "-C", str(ROOT), "write-tree", env=env).stdout.strip()


def ui_merge_tree(vendor, vendor_base):
    """(tree, conflict lines) of merging vendor_base..vendor into HEAD, rebranded."""
    ident = {**os.environ, **{f"GIT_{w}_{k}": "upstream" for w in ("AUTHOR", "COMMITTER") for k in ("NAME", "EMAIL")}}
    g = lambda *a, check=True: run("git", "-C", str(ROOT), *a, env=ident, check=check).stdout
    base = g("commit-tree", rebranded_tree(vendor_base), "-m", "base").strip()
    theirs = g("commit-tree", rebranded_tree(vendor), "-p", base, "-m", "theirs").strip()
    out = g("-c", "merge.conflictstyle=zdiff3", "merge-tree", "--write-tree", f"--merge-base={base}", "HEAD", theirs, check=False)
    return out.splitlines()[0], [l for l in out.splitlines() if l.startswith("CONFLICT")]


def vendor_commits():
    tip = git("rev-parse", f"refs/heads/{VENDOR}").strip()
    return tip, git("merge-base", "HEAD", tip).strip()


def cmd_ui(a):
    need("ui")
    cmd_ui_vendor(a)
    tip, base = vendor_commits()
    _, conflicts = ui_merge_tree(tip, base)
    print(f"{len(conflicts)} conflicts with HEAD")
    print("\n".join(conflicts))


def cmd_ui_merge(a):
    need("ui")
    if git("status", "--porcelain", "-uno").strip():
        die("the working tree has changes; commit them first")
    cmd_ui_vendor(a)
    tip, base = vendor_commits()
    if tip == base:
        print("already merged")
        return
    tree, conflicts = ui_merge_tree(tip, base)
    git("merge", "--no-ff", "--no-commit", "-s", "ours", VENDOR)
    git("read-tree", "-u", "--reset", tree)
    print(f"merge in progress; {len(conflicts)} files have conflict markers (they are already in the index):")
    print("\n".join(conflicts))


def cmd_ui_vendor(_):
    """vendor/bifrost-ui = the import commit's tree with ui/ replaced by upstream's,
    so `git merge vendor/bifrost-ui` is an ordinary merge touching only ui/."""
    need("ui")
    lock = load_lock()
    t = target(lock)
    tree = up("rev-parse", f"{t['commit']}:ui").strip()
    tip = run("git", "-C", str(ROOT), "rev-parse", "-q", "--verify", f"refs/heads/{VENDOR}", check=False).stdout.strip()
    parent = tip or lock["ui_import"]
    # Copy only the ui objects; upstream history stays out of this repository.
    objs = up("rev-list", "--objects", "--no-object-names", tree)
    pack = subprocess.run(["git", "-C", str(UP), "pack-objects", "--stdout", "-q"], input=objs.encode(), capture_output=True, check=True).stdout
    subprocess.run(["git", "-C", str(ROOT), "unpack-objects", "-q"], input=pack, check=True)
    with tempfile.TemporaryDirectory() as d:
        env = {**os.environ, "GIT_INDEX_FILE": os.path.join(d, "index")}
        g = lambda *a: run("git", "-C", str(ROOT), *a, env=env).stdout.strip()
        g("read-tree", parent)
        g("rm", "-r", "-q", "-f", "--cached", "ui")  # only the temporary index
        g("read-tree", "--prefix=ui/", tree)
        new = g("write-tree")
        if new == git("rev-parse", f"{parent}^{{tree}}").strip():
            print(f"{VENDOR} already holds {t['tag']}")
            return
        commit = g("commit-tree", new, "-p", parent, "-m", f"Vendor Bifrost ui/ at {t['tag']}\n\nUpstream: {t['commit']}")
    git("update-ref", f"refs/heads/{VENDOR}", commit, tip or "0" * 40)
    print(f"{VENDOR} -> {commit[:12]} ({t['tag']}); merge it with: git merge {VENDOR}")


def problems(lock, rows):
    out = []
    seen = set()
    for r in rows:
        if r["status"] not in STATUSES:
            out.append(f"{r['sha']}: unknown status {r['status']!r}")
        if r["status"] in ("na", "deferred", "rejected") and not r["note"]:
            out.append(f"{r['sha']}: {r['status']} without a reason")
        if r["sha"] in seen:
            out.append(f"{r['sha']}: duplicate row")
        seen.add(r["sha"])
    if lock["target"] and UP.exists():
        want = up("log", "--no-merges", "--abbrev=12", "--format=%h",
                  f"{lock['base']['commit']}..{lock['target']['commit']}").split()
        out += [f"{s}: not in the ledger" for s in want if s not in seen]
    return out


def cmd_verify(_):
    bad = problems(load_lock(), load_ledger())
    print("\n".join(bad) or "ok")
    sys.exit(bool(bad))


def cmd_advance(_):
    lock, rows = load_lock(), load_ledger()
    t = target(lock)
    bad = problems(lock, rows)
    todo = [r for r in rows if r["status"] == "todo"]
    if bad or todo:
        die(f"{len(todo)} rows are todo, {len(bad)} problems; decide them first")
    lock["base"] = {**t, "note": "every commit up to here is decided in ledger.tsv"}
    lock["target"] = None
    save_lock(lock)
    print(f"base is now {t.get('tag') or t['commit'][:12]}")


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("-u", "--upstream", default="bifrost", choices=sorted(PROFILES))
    s = p.add_subparsers(dest="cmd", required=True)
    for name, fn in (("check", cmd_check), ("fetch", cmd_fetch), ("contract", cmd_contract), ("ui", cmd_ui),
                     ("ui-vendor", cmd_ui_vendor), ("ui-merge", cmd_ui_merge), ("verify", cmd_verify), ("advance", cmd_advance)):
        s.add_parser(name).set_defaults(fn=fn)
    c = s.add_parser("triage")
    c.add_argument("tag", nargs="?")
    c.set_defaults(fn=cmd_triage)
    c = s.add_parser("list")
    c.add_argument("status", nargs="?", default="todo")
    c.set_defaults(fn=cmd_list)
    c = s.add_parser("set")
    c.add_argument("status")
    c.add_argument("sha", nargs="+")
    c.add_argument("--note")
    c.add_argument("--ours")
    c.set_defaults(fn=cmd_set)
    a = p.parse_args()
    use(a.upstream)
    a.fn(a)


if __name__ == "__main__":
    main()
