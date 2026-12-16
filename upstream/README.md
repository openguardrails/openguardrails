# Upstream sync (Bifrost, vLLM Semantic Router)

OGR is a Rust rewrite of [Bifrost](https://github.com/maximhq/bifrost) (Apache-2.0) and a fork of its UI.
Its routing brain re-implements [vLLM Semantic Router](https://github.com/vllm-project/semantic-router)
(vllm-sr, Apache-2.0) in Rust.
This directory records what OGR has taken from each upstream. `scripts/upstream.py` reads and writes it;
`-u vllm-sr` selects vllm-sr, the default is Bifrost.

| Bifrost | vllm-sr | What it holds |
|---|---|---|
| `bifrost.lock` | `vllm-sr.lock` | `base`: every upstream commit up to here is decided. `target`: the release being worked on. |
| `ledger.tsv` | `ledger-vllm-sr.tsv` | One row per upstream commit, with a decision. Edit it with `upstream.py set`. |
| `scope.tsv` | `scope-vllm-sr.tsv` | Upstream path → OGR area, or "not ported". Update it when OGR ports a new module. |

The two sets have the same format. They are separate files because both are keyed by sha and path of
their own repository. `scope-vllm-sr.tsv` may carry a 4th column (the port decision and why) for people.

Statuses: `todo`; `ported` (or fixed our own way); `na` (does not apply: module not ported, or not affected);
`deferred` (wanted, or maybe, later); `rejected` (decided against). The last three need a reason in `note`.
Notes starting with `auto:` come from the scope file, nobody read those commits.

## Each release (Bifrost)

Only `transports/v*` tags are followed, never upstream `dev`.

1. `scripts/upstream.py fetch`, then `triage`. Commits that touch only unported modules, tests, docs or CI become `na`.
2. `scripts/upstream.py contract` and `list`: read what is left. **Read the Rust code before deciding**; many upstream
   bugs do not exist here.
3. Security, billing and data-loss fixes first, right away. The rest in one batch.
4. Port behavior, not Go lines. Turn the upstream regression test into a Rust test, see it fail, then fix.
   Name the upstream PR in the test. Put `Upstream: <sha>` in the commit message.
5. `upstream.py set ported <sha> --ours <our commit> --note <what changed>`.
6. A ported feature is done when it works through the API and the CLI and is in the OpenAPI spec and the skill.
7. UI: see below.
8. `upstream.py verify`, then `advance` once nothing is `todo`, then `python3 scripts/gen_openapi.py` (it reads upstream's
   spec at the new base). When `openapi_base` is pinned, only the reviewed MCP client operations and schema
   follow the new base. Review the generated diff before moving the pin or removing it. The v2.9.1 pin
   keeps deferred relay grants, sorting options and log filters out of the public API.

Deferred rows stay in the ledger: `upstream.py list deferred` is the backlog.

## UI

`vendor/bifrost-ui` holds unmodified upstream `ui/` snapshots on top of the import commit, so upstream UI changes are
an ordinary merge:

    scripts/upstream.py ui          # preview: which files would conflict
    scripts/upstream.py ui-merge    # on a clean branch: snapshot the target's ui/ and start the merge

Both sides are rebranded (`BRAND` in the script) before the three-way merge, so our renames do not conflict and new
upstream text arrives as OpenGuardrails. Resolve the conflict markers it lists, then `git commit`.

Merge with a merge commit, never squash or rebase: the next merge needs the ancestry. Push `vendor/bifrost-ui`.

A clean merge is not a correct one. Afterwards: hide pages whose backend is not ported (check `list deferred`), look
for upstream names the rules missed, and run `npm run typecheck && npm test && npm run i18n:check`.
A UI commit can be `deferred` for its feature and still arrive with the merge.

## vLLM Semantic Router

Same steps with `-u vllm-sr` (`check`, `fetch`, `triage`, `list`, `set`, `verify`, `advance`); there is
no `ui` or `contract` step. Skill draft: `upstream/sync-vllm-sr.SKILL.md` (the Bifrost skill lives untracked in `.claude/skills/`; copy the draft to `.claude/skills/sync-vllm-sr/SKILL.md` to use it).

- **What is followed:** release tags `v*` (about quarterly). vllm-sr tags a release commit on top of
  `main` that `main` never merges back; the tool accepts that. For a fix that cannot wait for a release,
  `upstream.py -u vllm-sr triage origin/main` makes `main` the target (`tag: null`, `ref`).
- **Baseline:** the lock's base is the `main` commit the port design read (`after_tag: v0.5.0`); nothing
  before it is in the ledger, ports start from that tree.
- **The clone** (`references/vllm-sr`) is blobless and sparse (`src/semantic-router`, `config`, `docs`):
  the repository carries a website, training data and model assets. Add paths with
  `git sparse-checkout add`; never check out `website/` or models.
- **Scope follows the port.** Packages are `na` "(not ported)" until the Rust port lands.
  Then mark them as `ours`. `pkg/systemoneprotocol`,
  `pkg/systemonecodec`, `pkg/presets` and `config/schemas/systemone/` are `ours` from the start: they are
  the System One standard and question wording Ngila stays compatible with. Upstream lands ~800 commits a
  month; the scope keeps the ledger readable.
- **Port behavior, not Go lines**, as for Bifrost: read the Rust code first; many upstream fixes are for
  Go, Envoy or their Python model runtime and do not apply. Put `Upstream-vllm-sr: <sha>` in the commit
  message and the upstream test name in the Rust test. Start each ported file with the upstream
  project, source path, commit, license and a summary of changes. Preserve copyright headers.
- **Golden configs:** after `advance`, re-run the importer snapshots (`config/recipes/*` at the new base)
  once `ogr import vllm-sr` exists; a changed snapshot is a review item, not noise.
