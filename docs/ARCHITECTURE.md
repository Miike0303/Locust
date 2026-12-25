# Architecture

A map of the code. It names files and functions instead of line numbers, because lines move; where the map and the code disagree, the code is right. For the current state of the project see the [task index](../odd/TASKS.md) and the [improvement ledger](IMPROVEMENT-GOAL.md). Dated handoffs and reports are history.

## What it is

A game-translation tool: **extract** strings from a game into a per-game SQLite project, **translate** them with a provider, **validate**, then **inject** back into the game or **pack** a patch ZIP that end users **apply**/**roll back**. Two products share one engine: the desktop app and the `locust` CLI (the CLI is also the apply-only tool for players, `.github/workflows/release.yml` `cli` job).

## Workspace

Six Cargo members; `Cargo.toml` holds the workspace version:

| Crate | Role | Entry |
|---|---|---|
| `crates/core` | models, SQLite, `FormatPlugin` trait, translation engine (retry + rate limit), validation, placeholders, patch pack/apply/rollback, injection transactions, fonts, export | `crates/core/src/lib.rs` |
| `crates/formats` | 18 format plugins | `default_registry()` in `crates/formats/src/lib.rs` |
| `crates/providers` | translation providers | `default_registry(&AppConfig)` in `crates/providers/src/lib.rs` |
| `crates/server` | Axum JSON + WS API, loopback by default | `create_router` in `crates/server/src/lib.rs` |
| `crates/cli` | `locust` binary; use `locust --help` for subcommands | `Commands` in `crates/cli/src/main.rs` |
| `apps/desktop/src-tauri` | Tauri 2 shell; runs the Axum server in-process on an OS-allocated loopback port | `apps/desktop/src-tauri/src/main.rs` |

Frontend: React 19 + Vite 6 + TS, react-router, react-query, zustand (`apps/desktop/package.json`). Routes: `/`, `/dashboard`, `/editor`, `/review`, `/qa`, `/speakers`, `/memory`, `/settings` (`apps/desktop/src/App.tsx`).

## How the parts talk

```
React UI ──(Tauri invoke)───────────► src-tauri/commands.rs ─┐
    │                                                        ├─► locust-core ─► SQLite <game>.locust.db
    └──(HTTP /api/*, WS)──► Axum (same process in desktop) ──┘        │
                                                                     ├─► locust-formats (read/write game files)
locust CLI ─────────────────────────────────────────────────────────┴─► locust-providers (HTTP to MT APIs)
```

- **Dual transport.** `IS_TAURI` selects Tauri invoke or HTTP per operation (`apps/desktop/src/lib/api.ts`). Patch, memory, injection recovery, and backup restore/delete use HTTP in desktop; backup listings use `get_backups` through Tauri.
- **Port.** CLI `locust server` defaults to **7842**. Tauri keeps an OS-allocated `127.0.0.1:0` listener bound and reports its port through `invoke("get_server_port")`. Plain browser: `/api` via the Vite proxy in dev (UI port 1420, backend 7842; `apps/desktop/vite.config.ts`), `http://localhost:7842/api` in a production build. WebSockets go straight to the backend port.
- **HTTP API and local-client protection.** See `create_router` for routes rather than a fixed total. `/health` is at the root, everything else under `/api`. Two WebSockets: `/api/translate/ws/:job_id` and `/api/patch/ws/:job_id`. CORS permits the supported Tauri origins and, for `locust server` (`OriginPolicy::Loopback`), loopback HTTP origins with an explicit port; the desktop backend uses `OriginPolicy::DesktopWebview` and admits only its webview (plus `http://localhost:1420` in debug builds); the outer Host/Origin guard rejects foreign clients before handlers or CORS preflights run. Methods/headers are unrestricted within that origin policy, not globally permissive CORS.
- **Request body limits.** Catalog imports (`/api/import/po`, `/api/import/xliff`, `/api/import/tmx`, `/api/import/:format/preview` and `/apply`) and bulk row edits (`/api/strings/batch`, which search and replace sends in one request) accept bodies up to 64 MiB (`IMPORT_BODY_LIMIT` in `crates/server/src/lib.rs`); every other route keeps axum's 2 MB default and answers 413 above it. The desktop import dialog previews and applies by file path through Tauri commands, so these limits apply to the browser UI and direct API clients.
- **Concurrency.** Server admission uses a CAS guard per project (`try_project_operation` in `crates/server/src/lib.rs`). Background reads (`ProjectRead`) start only while the guard is free and do not take it, so they never make a save fail; they are refused when the database connection was replaced meanwhile (`Database::generation`). Game writes take a per-game, non-reentrant file lock (`crates/core/src/patch/lock.rs`).

## Data

Patch ZIPs contain `locust-patch.json` (schema version 1): patch metadata and file hashes, plus an optional `game` block with lowercase store keys, uppercase DLsite codes, a game version, and up to three pristine file fingerprints (smallest original size first, then path). `locust patch` accepts `--rj`, repeatable `--store-id`, and `--game-version`; it detects DLsite codes from the nearest game-path component unless `--no-detect-id` is set. `--astro` includes the identity and the written ZIP's size/hash in its catalog stub. Existing manifests without `game` remain compatible with apply/verify.
CLI and desktop share core identity resolution and release-entry rendering/writing. The desktop's copyable publish command targets PowerShell with single-quoted literal paths (embedded apostrophes are doubled), not portable shell syntax; uploads remain in the separate Rule95 site publisher. `POST /api/patch/pack` accepts `rj_code`, `store_ids`, `game_version`, `detect_id` (default true), and `entry_path`, while `GET /api/patch/identity` detects a code from the path string without opening a project.

Per-game project DB at `<game-parent>/<game-name>.locust.db`, with a fallback under the config dir (`resolve_project_db_path`, see `CLAUDE.md` "Project database"). Opening an existing project merges into it and preserves saved translations.

`init_schema` (`crates/core/src/database/schema.rs`) configures WAL, normal synchronization and foreign keys before running schema creation and migrations in one immediate transaction; errors roll back. It creates `project_metadata`, `textasset_originals`, `strings`, `glossary`, `translation_memory`, `validation_issues`, `translation_runs` and `injected_files`, and adds missing columns for older databases. Incompatible legacy injection recordings are replaced; the next injection rebuilds them.

`string_revisions` and triggers retain up to 50 text/status revisions per row. `project_content_revision` and triggers track a database identity and monotonic content token across writers. Global translation memory lives in `global_memory.db` and opens through the same `Database` schema (`crates/core/src/database/global_memory.rs`).

Config: `config_dir()/config.json`. `LOCUST_DATA_DIR` overrides the root (`crates/core/src/config.rs`). API keys are in `config.providers[id].api_key` in memory; on the default profile of Windows/macOS builds that call `locust_core::keystore::enable_os_store()` they are persisted in the OS credential store (service `project-locust`, account = provider id) and stripped from `config.json` once the store read-back matches (`crates/core/src/keystore.rs`, `AppConfig::load_with`/`save_with`); otherwise they stay in the file. They are never read from env. Other env vars: `LOCUST_CONFIG` (command line only) and `LOCUST_BACKUP_ROOT` (command line and server) and `LOCUST_FILE_WORKERS` (files that Ren'Py and RPG Maker MV/MZ read at the same time: one by default, eight at most).

## Formats (18)

Registered in `default_registry()` (`crates/formats/src/lib.rs`), where the order matters: the first plugin that recognises a game takes it. Stable is the default of the `FormatPlugin` trait (`crates/core/src/extraction.rs`), inherited by `rpgmaker-mv`, `rpgmaker-vxa` and `renpy`. The other 15 override it to Experimental: html, nscripter, kirikiri, kirikiri-scn, qsp, tyrano, sugarcube, unity, unreal, vntextpatch, wolf, yuris, liarsoft, gswin, godot-dialogic. No registered plugin is ComingSoon. `wasm-plugins` remains non-default and inert in shipped builds.

Unity SerializedFile supports **v17–v22** containers (`crates/formats/src/unity_serialized.rs`). Structural readers and bounded type-tree layouts cover TextAsset, TextMesh, GUIText and identified MonoBehaviour display fields; unsupported schemas stay opaque. Supported UI fields use complete in-file layouts or verified MonoScript properties-hash layouts; this is not arbitrary full-tree serialization or general object-table rewriting. Validated TextAsset resizing is separate from fixed-size field injection.

Mono builds also ship their scripts in `<Game>_Data/Managed/*.dll`. `dotnet_metadata.rs` reads the class and field declarations (never code), and `unity_types.rs` derives from them how Unity saves an object. A declared layout is used only when it fits the object to its last byte. It reads text components of any TextMesh Pro version and offers the visible fields that the search for text lengths skips (field index 1,000,000 and up). A field is a lookup key, and not offered this way, when its name says so (`SessionRule`, `itemKey`) or when another field in the files of the data folder repeats its text. IL2CPP builds have no `Managed` folder: their text components are read with the four layouts that Unity has saved up to the text since 2018, when exactly one of them gives a readable text. The byte scan reads no object of a serialized file.

## Providers

Always registered: google, mock, argos, lmstudio, ollama. Key-gated: deepl, openai, claude, deepseek, grok, gemini. `grok-sub` is registered when OAuth tokens exist. `antigravity` is registered when executable discovery succeeds. Any unknown config id with a `base_url` becomes an OpenAI-compatible provider. Retry and rate limiting are applied at one call site (`crates/core/src/translation/manager.rs`, with `retry.rs` and `rate_limit.rs`). Mock output is never written to translation memory.

## Frontend state

`projectStore` (open project), `editorStore` (filter/selection/single job/validation worklist), `queueStore` (batch queue, module-level `activeJobId`), `draftStore` (localStorage drafts, cross-tab sync) — `apps/desktop/src/stores/*`. Frontend single-job and queue starts are mutually exclusive through `canStartSingleJob`/`canStartQueue` (`apps/desktop/src/lib/translationJob.ts`), while their session tracking remains separate. UI i18n uses matching `en.ts`/`es.ts` catalogs: `es` is typed against `en`, and tests check key parity (`apps/desktop/src/lib/i18n/i18n.test.ts`).

## Tests and CI

[CONTRIBUTING.md](../CONTRIBUTING.md) lists the five checks and how to run part of them. [IGNORED-TESTS.md](IGNORED-TESTS.md) says what the ignored tests need. The frontend runner is `tsx --test`; it does not drive the native Tauri window or a real game. `tools/ui_release_lifecycle.mjs` drives the production page in a real headless Chrome against a real server.

CI (`.github/workflows/ci.yml`) runs on `v*` tags and by hand, not on every push. It runs the same checks on Ubuntu and Windows, with the versions of Node and Rust that the file names, plus the Python tool suites. The [task index](../odd/TASKS.md) records the last observed runs.
