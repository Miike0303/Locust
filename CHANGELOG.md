# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Security

- Provider API keys are stored in the Windows Credential Manager (macOS Keychain on macOS) instead of `config.json`. A key still in the file is migrated on first load and removed from the file only after the store confirms it; if the store is unavailable the key stays in the file as before. Isolated profiles (`LOCUST_DATA_DIR`) and custom config paths keep keys in their own file; Linux keeps the 0600 file.
- Downgrading: an older Locust does not read the credential store, so after migration it sees no key and the user must enter it again; the entry stays in Credential Manager until removed by hand.
- The desktop webview now runs under a Content-Security-Policy (no `unsafe-inline`/`unsafe-eval` for scripts) instead of `"csp": null`.
- A configuration update that changes a provider's `base_url` now drops the stored API key unless it brings a new one, and `PATCH /api/config` refuses to change `providers.<id>.extra.agy_path` (a program path; edit `config.json`). A per-session API secret is a design note only: `docs/DESIGN-API-SESSION-SECRET.md`.
- On Unix every save of `config.json` makes the file owner-only (0600), even when an older file was world-readable. Keys of providers removed from the configuration, and keys cleared by a save, are deleted from the credential store only after the file is written.
- Applying a patch refuses before staging, and a patch download refuses before writing, when the target volume lacks free space for the declared size plus a reserve of the larger of 1 GiB and 5% of the volume, never more than 8 GiB (Windows, Linux and macOS). A download with no announced length is re-checked every 16 MiB and stops before it uses the reserve. A volume whose free space cannot be read, or that reports no size at all (some network and FUSE mounts), is not checked. The 32 GiB ceilings are unchanged.
- `locust apply --url` and the HTTP `zip_url` refuse a plain `http://` patch URL unless `--allow-insecure-http` / `allow_insecure_http: true` is given. A download prints its SHA-256, and `locust apply --sha256 <hex>` refuses a patch that does not match.
- Reading a Ren'Py `.rpa` archive is now bounded: the index parser stops at the operation, stack, memo, string and nesting caps of the script-pickle reader and at a budget on copied nodes (a few dozen bytes could double a list until the app aborted), and an index may list at most 100,000 members and at most 1 GiB of script data in total (members may overlap). Every appended or copied value is depth-checked (a nested-list pickle can no longer overflow the stack), and member names are capped at 4096 bytes each and 16 MiB in total. Extraction also refuses when the temp volume lacks free space for the declared bytes plus the reserve.
- The patch download address check now also refuses 192.0.0.0/24, 192.0.2.0/24, 198.18.0.0/15, and IPv6 6to4, NAT64 and Teredo addresses that embed a non-public IPv4 address.
- Patch entry names such as `CON .txt` or `COM²` are refused as Windows device names: spaces and dots before the extension are ignored and the superscript-digit COM/LPT names are included.

## [0.3.0] - 2026-11-29

### Added

- Project and QA dashboards, plus a speaker workspace with project-specific character notes for translation context.
- Saved batch queues, persistent editor drafts, per-string revision history and restoration of earlier text.
- Fuzzy translation-memory suggestions and project-scoped glossary editing.
- Configurable model context windows and pricing, with prospective translation estimates.
- TMX project catalogs through CLI, desktop and HTTP, using the restricted bilingual plaintext profile; scoped exports and import previews with language checks.
- A guided fast workflow, translation of selected files or rows, and RPG Maker text-fit estimates with font refresh.
- Warnings for changed visible numbers and inconsistent translations, plus file-scoped review.
- Experimental Godot/Dialogic support for selected standalone Godot 4.0–4.4 PCK v2 and Godot 4.5+ PCK v3 archives, including literal character display names. Newer profiles have synthetic-fixture coverage only.
- Additional RPG Maker fields, numbered NScripter continuation scripts and literal HTML textarea text; expanded format-specific Unity, Unreal and visual-novel resource handling.
- Safe Japanese → English → Spanish pipeline profiles for Ren'Py, RPG Maker MV/MZ, KiriKiri and generic HTML, with complete-pivot validation, source provenance and binary-capacity checks.
- Patch packaging, URL download/apply, rollback, backup listing/restoration and restoration previews across CLI and desktop workflows; optional distribution-entry preparation and faster patch compression options.
- English and Spanish desktop interface languages, separate from the translation target.
- Standalone CLI binaries for Windows x64, macOS ARM64/x64 and Linux x64, so players can apply patches without the desktop app.
- AI providers now receive each dialogue line together with the lines around it in the same script (three before and one after by default, with saved translations and the speaker when the script names one), so pronouns, gender and tone follow the scene. `locust translate --dialogue-window <N>` changes the number of previous lines; `0` turns it off, and the translation dialog has a matching "Send nearby lines as context" switch. Google, DeepL and Argos translate source text only and are unchanged.
- Experimental support for Liar-soft visual novels: dialogue, speaker names and choices are read from the compiled `.gsc` scripts in `scr.xfl`, and a translated copy of the archive is written without touching the commands.
- Experimental support for GsWin visual novels: messages, speaker names, choices and scene titles are read from the `Scw5.x` scripts in a `DataPack5` archive. Its strings are CP932, so a translation with characters outside it, such as Spanish accents, is reported and left out instead of being altered.
- Experimental support for KiriKiri compiled scenes: dialogue is read from loose PSB `.scn` files in a game folder or its `unencrypted` folder, with the speaker as context. Protected XP3 archives are still not opened.
- TyranoScript dialogue keeps the speaker named by the preceding `#name` line, including plain character ids.

### Changed

- Each game uses its own SQLite project database. Reopening merges saved work, preserves translations and approvals, and resets changed source text to pending. Complete extraction removes disappeared rows; incomplete extraction preserves absent saved rows and reports warnings.
- Improved translation, backup, glossary, database and editor performance. Backup generations can share verified identical payload files while retaining independent restore inventories.
- Provider-specific batching, transient-error retries and rate limits respect configured settings and supported engine controls.
- Improved compact layouts, keyboard editing, screen-reader support and English/Spanish workflow and recovery guidance.
- Desktop installers are now MSI (Windows), DMG and app bundle (macOS) and AppImage (Linux), the formats the in-app updater can update. NSIS, deb and rpm packages are no longer produced.
- Opening a second copy of the desktop app focuses the running window instead.
- Opening projects, the pre-open check and the backup list no longer freeze the window. Updates wait until running translation or patch jobs finish.

### Fixed

- Preserved saved translations during incomplete extraction and changes to Unity identifier collisions.
- Preserved queue ownership across connection loss and reported actual patch outcomes after cancellation.
- Prevented stale approvals, glossary edits and exports from affecting newer text or another project.
- Preserved review drafts, literal replacement text, multiline PO comments, CRLF catalog source identity and editor pagination.
- Improved provider retry classification, per-row Ollama context and glossary, DeepL response validation, complete-request cost preflight and CLI cancellation.
- Retained reported tokens and cost when paid-provider answers are rejected.
- Refused Wolf RPG and YU-RIS translations that change characters during Shift-JIS encoding.
- Improved source checks, byte preservation and supported engine-control handling during extraction and injection. Injection and patch operations refuse unsafe provenance, drift and interrupted or incompatible state before writing.
- Google, DeepL and Argos no longer translate each wrapped line of an RPG Maker MV/MZ message as a separate sentence, and injected messages keep the speaker name on its own line with its capital letter.
- RPG Maker MV games with their data folder at the game root receive Add-mode language files next to that data.
- Catalog imports from the browser accept files up to 64 MiB, and external links open in the system browser from the installed app.
- Renewed Grok subscription tokens are kept for the session when the token file cannot be written.

### Security

- Hardened archive paths, bounded malformed archive reads, validated every patch-download redirect and updated several vulnerable dependencies. Some dependency findings remain unresolved.
- The desktop app's local backend accepts requests only from its own window; other local web pages are refused.
- Release publication verifies every updater signature against the app's public key before publishing.

### Known issues

- Experimental formats have limited fixture or sample-game coverage. Broader native-app, gameplay, font, layout and translation-quality acceptance remains incomplete; Godot 4.4/v3 game launches are unverified.
- Encrypted or unsupported resources and some format-specific encodings remain outside support. Shift-JIS refusal does not add accented-Spanish runtime support to YU-RIS.
- Windows Authenticode signing and Apple signing/notarization are not configured. Updater signing and installation still require release acceptance; these notes do not establish successful delivery on every platform.

## [0.2.0] - 2026-10-17

### Added

- Desktop interface language: English and Spanish, selectable under Settings → Appearance → Interface language (`locust.ui.language`). Separate from the translation target language.
- CLI binaries on GitHub Releases (`locust-x86_64-windows.exe`, `locust-aarch64-macos`, `locust-x86_64-macos`, `locust-x86_64-linux`) so players can run `locust apply` without installing the desktop app.
- Two-platform CI for frontend build/unit tests, Rust format/lint/workspace tests, Python pipeline/replay/RGSS oracles and offline updater-manifest checks.
- Native Godot/Dialogic support, explicitly **Experimental**: selected standalone Godot 4.0–4.3 PCK v2 archives, bounded timeline/character text extraction, translated archive copies, Direct revisions and strict patch/rollback workflows. Unsupported constructs report extraction warnings; this is not general Godot resource or encryption support.
- Safe JA→EN→ES wrapper profiles for Ren’Py, RPG Maker MV/MZ, KiriKiri and, now, generic HTML as the fourth profile. HTML verifies ordered visible slots and full artifact bytes before packaging. Optional per-phase glossaries and conservative English seed filtering are bound to resume/configuration proofs.
- Independent RPG Maker VX Ace QA for a **six-row synthetic fixture**, checking EN/ES full injected artifacts and Spanish install/rollback/reapply. This does not admit XP/VX/Ace into the generic safe wrapper.
- Pivot projects with immutable physical-source provenance, complete-pivot validation, binary-capacity preflight and explicit opt-in for lossy binary fitting.
- Patch packaging, URL verification/apply, strict baseline binding, rollback preview, backup listing/restoration and optional distribution-entry preparation across CLI and desktop workflows.
- Additional experimental format profiles and bounded Unity SerializedFile/TextAsset, Unreal LocRes/PAK/IoStore, and visual-novel resource handling; capabilities and limits remain format-specific.
- Desktop project resume, in-memory editor drafts retained across navigation (not app reload/exit), review/validation worklists, project-scoped glossary and translation memory, accessible dialogs, semantic appearance tokens and clearer English/Spanish recovery guidance.

### Changed

- Each game now has its own SQLite file at `<game-parent>/<game-name>.locust.db` (fallback under the app data `projects/` directory if the parent is not writable). Desktop and HTTP open no longer share one global `project.db`.
- Opening a project **merges** instead of wiping: existing translations, statuses, and provider attribution survive. Changed source text keeps its translation but resets status to pending. Complete extractions remove disappeared IDs; incomplete extractions preserve absent saved rows and report warnings. Failed opens keep the live project. Verified Direct projects can resume saved rows without re-extracting translated output.
- Provider retry and per-provider-id rate limiting are wired at the single call site in `locust-core::translation` (previously unused). Transient failures only (429/5xx/timeout/network); auth errors are not retried; exponential backoff with jitter; overall deadline; cancellation wins during backoff. Provider-specific batch defaults, glossary hints and length-aware retries respect explicit settings and physical byte limits.
- Backup generations can share verified identical payload files while retaining independent restore inventories; external corruption of shared payloads can affect multiple backups.
- Release metadata is synchronized at 0.2.0 without dependency upgrades. Signed Tauri updater artifacts are explicitly enabled; manifest generation pairs each installer with its exact signature, including Windows ARM64, and refuses HTTP errors, malformed signatures, ambiguous assets or zero complete pairs without replacing an existing manifest. Partial-platform manifests remain supported.

### Fixed

- Opening a project no longer `DELETE FROM strings` on a shared database, which previously destroyed translations and approvals for every other game.
- Injection and patch operations reject unsafe provenance, drift, interrupted/ambiguous state and incompatible representations before mutation. YU-RIS Spanish guidance explains Shift-JIS refusal while preserving raw diagnostics; it does not add accented-Spanish runtime support.
- CRLF-saved PO/XLIFF catalogs preserve source identity; stale sources still refuse. RPG Maker message wrapping/list boundaries, format-aware placeholders and runaway repetition handling preserve supported engine controls.
- Concurrent saves detect stale edits, review approval saves current text, incomplete translation jobs no longer report unqualified success, and reconnectable job streams retain cancellation and terminal results.

### Verification limits

- Artifact/fixture checks are not certification of native Tauri windows, gameplay, fonts, layout or human linguistic quality. Live Spanish YU-RIS compatibility, broader structural Add confirmation, generic RGSS pipelines and arbitrary encrypted resources remain unproved or unsupported. See [the current task index](odd/TASKS.md) and format-specific guides for bounded evidence.
- Release publication and signing-key correspondence require exact-candidate hosted CI and inspection of uploaded assets; this changelog is not proof that all release platforms succeeded.
