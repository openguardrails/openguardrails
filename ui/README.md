# OpenGuardrails Console

The web console for the OpenGuardrails gateway (`ogr-http`). It is a fork of the
[Bifrost](https://github.com/maximhq/bifrost) UI (Apache-2.0, see `NOTICE.md`),
rebranded, with Guardrails (rules, providers/profiles, approvals) built into the
open-source build.

The console is for humans. Agents should use the management API
(`/openapi.json`) or the `ogr` CLI.

## Develop

```bash
npm ci
OGR_PORT=8080 npm run dev     # Vite on :3000, proxies /api to the gateway on $OGR_PORT
```

## Build

```bash
npm run build                 # vite build -> ui/dist, then tsc --noEmit
```

`ui/dist` is embedded into the `ogr-http` binary at compile time
(`transports/ogr-http/src/ui.rs`, rust-embed). From the repo root, `make ui`
builds it; rebuild the gateway afterwards (`cargo build -p ogr-http`).

## Checks

```bash
npm run typecheck
npm run lint                  # oxlint (warnings only upstream)
npm test                      # vitest
npm run i18n:check            # hardcoded strings + locale catalogs vs en
```

## Layout

- `app/` – TanStack Router file routes (`layout.tsx` = route, `page.tsx` = view).
- `app/workspace/guardrails/` – Guardrails rules, providers (profiles), approvals.
- `app/workspace/home/` – Landing page (quickstart, agent pointers).
- `app/_fallbacks/enterprise/` – Placeholders for OpenGuardrails Enterprise features
  (`@enterprise` alias; an enterprise overlay can replace them).
- `lib/store/apis/` – RTK Query API slices (`guardrailsApi.ts` for guardrails).
- `locales/<lang>/<namespace>.json` – i18next catalogs; `en` is the source of truth.

## i18n

Copy uses `i18next`. English is the source and fallback; zh-CN, zh-TW, ja, ko,
es, pt, fr, de, it and ru are also shipped. The selected language is persisted
in `localStorage` under `ogr.locale`.

## License

Apache-2.0. Portions derived from Bifrost (Apache-2.0).
