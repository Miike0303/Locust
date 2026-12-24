# Architecture

Map at the observed `main` checkpoint `fe9d7b0`, a documentation-only closeout of hosted-tested source `530d705`. Start with the [improvement ledger](IMPROVEMENT-GOAL.md), especially its latest **Done** entry and backlog; dated handoffs are historical evidence, not the current queue. Code is authoritative when this map disagrees; this snapshot is not a promise about later changes. Later state: v0.2.0 source is on `main` at `eddbab8` ([release ledger](../odd/tasks/release-v0.2.0.md)); the 2026-10-19 [project report](PROJECT-REPORT-2026-10-19.md) has current counts.

## What it is

A game-translation tool: **extract** strings from a game into a per-game SQLite project, **translate** them with a provider, **validate**, then **inject** back into the game or **pack** a patch ZIP that end users **apply**/**roll back**. Two products share one engine: the desktop app and the `locust` CLI (the CLI is also the apply-only tool for players, `.github/workflows/release.yml` `cli` job).

## Workspace

Six Cargo members (`Cargo.toml:2-9`), workspace package version **0.3.0** (`Cargo.toml:13`):

| Crate | Role | Entry |
|---|---|---|
| `crates/core` | models, SQLite, `FormatPlugin` trait, translation engine (retry + rate limit), validation, placeholders, patch pack/apply/rollback, injection transactions, fonts, export | `crates/core/src/lib.rs:1-19` |
| `crates/formats` | 18 format plugins | `default_registry()` `crates/formats/src/lib.rs:38-62` |
| `crates/providers` | translation providers | `default_registry(&AppConfig)` `crates/providers/src/lib.rs:110-252` |
| `crates/server` | Axum JSON + WS API, loopback by default | `create_router` `crates/server/src/lib.rs:486`, bind `:549-568` |
| `crates/cli` | `locust` binary; use `locust --help` for subcommands | enum `crates/cli/src/main.rs:80-380` |
| `apps/desktop/src-tauri` | Tauri 2 shell; runs the Axum server in-process on an OS-allocated loopback port | `apps/desktop/src-tauri/src/main.rs:25-57` |

Frontend: React 19 + Vite 6 + TS, react-router, react-query, zustand (`apps/desktop/package.json`). Routes `/`, `/editor`, `/review`, `/memory`, `/settings` (`apps/desktop/src/App.tsx:39-43`).

## How the parts talk

```
React UI ──(Tauri invoke, 28 cmds)──► src-tauri/commands.rs ─┐
    │                                                        ├─► locust-core ─► SQLite <game>.locust.db
    └──(HTTP /api/*, WS)──► Axum (same process in desktop) ──┘        │
                                                                     ├─► locust-formats (read/write game files)
locust CLI ─────────────────────────────────────────────────────────┴─► locust-providers (HTTP to MT APIs)
```

- **Dual transport.** `IS_TAURI` selects Tauri invoke or HTTP per operation (`apps/desktop/src/lib/api.ts:1`, `:393-729`). Patch, memory, injection recovery, and backup restore/delete use HTTP in desktop; backup listings use `get_backups` through Tauri (`:725-737`).
- **Port.** CLI `locust server` defaults to **7842** (`crates/cli/src/main.rs:375-379`). Tauri keeps an OS-allocated `127.0.0.1:0` listener bound and reports its port through `invoke("get_server_port")` (`apps/desktop/src-tauri/src/main.rs:25-57`, `apps/desktop/src/lib/api.ts:30-44`). Plain browser: `/api` via the Vite proxy in dev (UI port 1420, backend 7842; `apps/desktop/vite.config.ts:7-15`), `http://localhost:7842/api` in a production build (`api.ts:44`). WebSockets go straight to the backend port (`apps/desktop/src/lib/api.ts:952-963`).
- **HTTP API and local-client protection.** See `create_router` (`crates/server/src/lib.rs:486-547`) for routes rather than a fixed total. `/health` is at the root, everything else under `/api`. Two WebSockets: `/api/translate/ws/:job_id` (`:509`) and `/api/patch/ws/:job_id` (`:517`). CORS permits the supported Tauri origins and, for `locust server` (`OriginPolicy::Loopback`), loopback HTTP origins with an explicit port; the desktop backend uses `OriginPolicy::DesktopWebview` and admits only its webview (plus `http://localhost:1420` in debug builds) (`:371-408`, `:460-470`); the outer Host/Origin guard rejects foreign clients before handlers or CORS preflights run (`:473-486`, `:541-545`). Methods/headers are unrestricted within that origin policy, not globally permissive CORS.
- **Request body limits.** Catalog imports (`/api/import/po`, `/api/import/xliff`, `/api/import/tmx`, `/api/import/:format/preview` and `/apply`) and bulk row edits (`/api/strings/batch`, which search and replace sends in one request) accept bodies up to 64 MiB (`IMPORT_BODY_LIMIT` in `crates/server/src/lib.rs`); every other route keeps axum's 2 MB default and answers 413 above it. The desktop import dialog previews and applies by file path through Tauri commands, so these limits apply to the browser UI and direct API clients.
- **Concurrency.** Server admission uses a CAS guard per project (`try_project_operation` in `crates/server/src/lib.rs`). Background reads (`ProjectRead`) start only while the guard is free and do not take it, so they never make a save fail; they are refused when the database connection was replaced meanwhile (`Database::generation`). Game writes take a per-game, non-reentrant file lock (`crates/core/src/patch/lock.rs:96-105`, `:12-24`).

## Data

Patch ZIPs contain `locust-patch.json` (schema version 1): patch metadata and file hashes, plus an optional `game` block with lowercase store keys, uppercase DLsite codes, a game version, and up to three pristine file fingerprints (smallest original size first, then path). `locust patch` accepts `--rj`, repeatable `--store-id`, and `--game-version`; it detects DLsite codes from the nearest game-path component unless `--no-detect-id` is set. `--astro` includes the identity and the written ZIP's size/hash in its catalog stub. Existing manifests without `game` remain compatible with apply/verify.
CLI and desktop share core identity resolution and release-entry rendering/writing. The desktop's copyable publish command targets PowerShell with single-quoted literal paths (embedded apostrophes are doubled), not portable shell syntax; uploads remain in the separate Rule95 site publisher. `POST /api/patch/pack` accepts `rj_code`, `store_ids`, `game_version`, `detect_id` (default true), and `entry_path`, while `GET /api/patch/identity` detects a code from the path string without opening a project.

Per-game project DB at `<game-parent>/<game-name>.locust.db`, with a fallback under the config dir (`resolve_project_db_path`, see `CLAUDE.md` "Project database"). Opening an existing project merges into it and preserves saved translations.

`init_schema` (`crates/core/src/database/schema.rs:8`) configures WAL, normal synchronization and foreign keys before running schema creation and migrations in one immediate transaction (`:14`, commit at `:233`); errors roll back. It creates `project_metadata`, `textasset_originals`, `strings`, `glossary`, `translation_memory`, `validation_issues`, `translation_runs` and `injected_files`, and adds missing columns for older databases. Incompatible legacy injection recordings are replaced; the next injection rebuilds them (`:15-35`).

`string_revisions` and triggers retain up to 50 text/status revisions per row (`:151-189`). `project_content_revision` and triggers track a database identity and monotonic content token across writers (`:190-232`). Global translation memory lives in `global_memory.db` and opens through the same `Database` schema (`crates/core/src/database/global_memory.rs:13-27`, `crates/core/src/database/connection.rs:8-19`).

Config: `config_dir()/config.json`. `LOCUST_DATA_DIR` overrides the root (`crates/core/src/config.rs:180-208`). API keys are in `config.providers[id].api_key` in memory; on the default profile of Windows/macOS builds that call `locust_core::keystore::enable_os_store()` they are persisted in the OS credential store (service `project-locust`, account = provider id) and stripped from `config.json` once the store read-back matches (`crates/core/src/keystore.rs`, `AppConfig::load_with`/`save_with`); otherwise they stay in the file. They are never read from env (`crates/providers/src/lib.rs:19`, `:131`). Other env vars: `LOCUST_CONFIG` (`crates/cli/src/main.rs:75`), `LOCUST_BACKUP_ROOT` (`crates/cli/src/main.rs:635-649`).

## Formats (15)

Registered at `crates/formats/src/lib.rs:38-62`. Stable is the trait default (`crates/core/src/extraction.rs:101-103`), inherited by `rpgmaker-mv`, `rpgmaker-vxa` and `renpy`. The other 12 override it to Experimental: html, nscripter, kirikiri, qsp, tyrano, sugarcube, unity, unreal, vntextpatch, wolf, yuris, godot-dialogic (e.g. `crates/formats/src/unity.rs:2812-2815`). No registered plugin is ComingSoon. `wasm-plugins` remains non-default and inert in shipped builds (`crates/core/Cargo.toml:47-49`).

Unity SerializedFile supports **v17–v22** containers (`crates/formats/src/unity_serialized.rs:82-84`, `:407-415`). Structural readers and bounded type-tree layouts cover TextAsset, TextMesh, GUIText and identified MonoBehaviour display fields; unsupported schemas stay opaque (`:6-26`, `:488-489`, `:1581-1730`). Supported UI fields use complete in-file layouts or verified MonoScript properties-hash layouts (`:34-38`); this is not arbitrary full-tree serialization or general object-table rewriting. Validated TextAsset resizing is separate from fixed-size field injection.

Mono builds also ship their scripts in `<Game>_Data/Managed/*.dll`. `dotnet_metadata.rs` reads the class and field declarations (never code), and `unity_types.rs` derives from them how Unity saves an object. A declared layout is used only when it fits the object to its last byte. It reads text components of any TextMesh Pro version and offers the visible fields that the search for text lengths skips (field index 1,000,000 and up). A field is a lookup key, and not offered this way, when its name says so (`SessionRule`, `itemKey`) or when another field in the files of the data folder repeats its text. IL2CPP builds have no `Managed` folder: their text components are read with the four layouts that Unity has saved up to the text since 2018, when exactly one of them gives a readable text. The byte scan reads no object of a serialized file.

## Providers

Always registered: google, mock, argos, lmstudio, ollama. Key-gated: deepl, openai, claude, deepseek, grok, gemini. `grok-sub` is registered when OAuth tokens exist. `antigravity` is registered when executable discovery succeeds. Any unknown config id with a `base_url` becomes an OpenAI-compatible provider (`crates/providers/src/lib.rs:110-252`). Retry and rate limiting are applied at one call site (`crates/core/src/translation.rs:1034-1080`). Mock output is never written to translation memory (`translation.rs:1259`, `:2469`).

## Frontend state

`projectStore` (open project), `editorStore` (filter/selection/single job/validation worklist), `queueStore` (batch queue, module-level `activeJobId`), `draftStore` (localStorage drafts, cross-tab sync) — `apps/desktop/src/stores/*`. Frontend single-job and queue starts are mutually exclusive through `canStartSingleJob`/`canStartQueue` (`apps/desktop/src/lib/translationJob.ts:8-19`), while their session tracking remains separate. UI i18n uses matching `en.ts`/`es.ts` catalogs: `es` is typed against `en`, and tests check key parity (`apps/desktop/src/lib/i18n/es.ts:4`, `apps/desktop/src/lib/i18n/i18n.test.ts`).

## Tests and CI

Observed [hosted run 37551095569](https://github.com/Miike0303/Locust/actions/runs/37551095569) at exact tested source **`530d705`**, subsequently delivered to `main` (see the ledger's latest **Done** entry):

| Job | Rust passed / failed / ignored | Frontend passed / failed / ignored |
|---|---|---|
| Ubuntu 22.04 | 1989 / 0 / 19 | 104 / 0 / 0 |
| Windows | 1999 / 0 / 19 | 104 / 0 / 0 |

Both jobs passed clean `npm ci`, frontend build/type-check, frontend unit tests, `cargo fmt --all --check`, strict workspace/all-target Clippy and `cargo test --workspace`, including the Tauri crate. Ignored tests were not run. The frontend runner is `tsx --test` (`apps/desktop/package.json:11`); this is not native Tauri UI or game-runtime coverage. The separate headless PO error check passed 3/3 against mocked responses, not a live backend.

**CI triggers:** CI runs on `v*` tags and `workflow_dispatch` (`.github/workflows/ci.yml:4-8`). Jobs use Ubuntu 22.04 and `windows-latest` (`:19`, `:93`), Node 24 and Rust 1.94.0 (`:35-45`, `:106-116`). Both run CLI-backed Python suites, frontend build/unit tests, fmt, strict Clippy and workspace tests (`:50-89`, `:121-157`); Windows also runs the isolated x86 Unicode runtime proof (`:97-99`). Workspace checks include Tauri; they require the frontend build first.

## State and continuation

The parent confirmed remote and local `main` at **`fe9d7b0`**, a documentation-only closeout with source/workflow unchanged from hosted-tested `530d705`. This records that checkpoint, not an evergreen clean-tree or verification claim. Older dirty/incomplete-checkout and unpublished-commit snapshots are not current state.

Use the [ledger](IMPROVEMENT-GOAL.md) for current backlog, completed evidence and remaining limits, including cross-repository work. No sibling checkout was inspected for this refresh. The authorized sequence is one bounded work unit → complete checks → publish the feature branch and pass manual CI → fast-forward `main` before the next unit.
