# Contributing to Locust

Thanks for helping. This guide gets you from a fresh clone to a pull request that passes the main checks CI runs. Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) first for the map of the code.

## Quick path

1. Install the toolchain (table below).
2. Build the frontend once: the Rust workspace needs `apps/desktop/dist`.
   ```bash
   npm --prefix apps/desktop ci
   npm --prefix apps/desktop run build
   ```
3. Make your change on a branch, with tests.
4. Run the five checks in [Before you open a pull request](#before-you-open-a-pull-request). All must pass.
5. Open the pull request and describe what changed, why, and how you tested it.

## Toolchain

| Tool | Version | Notes |
|---|---|---|
| Rust | 1.94.0 | The version CI pins. Select it in your clone with `rustup override set 1.94.0`: a newer Clippy can add lints that fail check 4. Older than 1.89 cannot work: Locust uses the standard-library file-lock API stabilized in 1.89. Only 1.94.0 is tested. |
| Node.js | 24 (CI); 22 or later | For the React + Vite frontend in `apps/desktop`. The unit-test command passes glob patterns to Node's test runner, which Node 20 does not support. |
| Python | 3.12 | Only for the scripts and their tests under `tools/` and `scripts/`. |
| Windows | MSVC build tools; Developer Mode on | CI builds with the MSVC toolchain. Several tests create symbolic links, which Windows allows only in Developer Mode or from an administrator shell. |
| Linux | `build-essential libwebkit2gtk-4.1-dev libappindicator3-dev librsvg2-dev patchelf libssl-dev` | The packages CI installs on Ubuntu 22.04 (plus a C compiler), needed to build the Tauri desktop crate. |
| macOS | Xcode Command Line Tools | Release builds include macOS, but CI does not run the checks there. |

## Before you open a pull request

Run these five checks locally, from the repository root. CI runs them in this order:

```bash
npm --prefix apps/desktop run build                              # 1. type-check + production build
npm --prefix apps/desktop run test:unit                          # 2. frontend unit tests
cargo fmt --all --check                                          # 3. formatting
cargo clippy --locked --workspace --all-targets -- -D warnings   # 4. lints, warnings are errors
cargo test --locked --workspace                                  # 5. Rust tests, including the Tauri crate
```

Clippy needs `--all-targets` to lint the test code too. `--locked` fails when `Cargo.lock` would change, as it does in CI.

CI also runs checks these five do not cover: the Python suites against the built CLI, the CLI lifecycle scripts, a desktop startup self-test, the updater signature check, and browser runs of the production UI (see `.github/workflows/ci.yml`). A change to the CLI or the UI can pass the five checks and still fail one of those.

CI runs on version tags and on manual dispatch, not automatically on pull requests. A maintainer starts it; for a branch in a fork, they first push it to this repository. A clean local run saves a round trip.

## Run the app while you work

| What | Command |
|---|---|
| Desktop app, with live reload of the frontend | `npm --prefix apps/desktop run tauri dev` |
| Interface in a browser, no desktop shell | `cargo run -p locust-cli -- server` in one terminal and `npm --prefix apps/desktop run dev` in another; open `http://localhost:1420` |

Set `LOCUST_DATA_DIR` to a scratch folder first (see [Writing tests](#writing-tests)). The `mock` provider translates without a network or a key.

## Add a game format

1. Write the plugin in `crates/formats/src/<name>.rs`: implement `FormatPlugin` and return `Experimental` from `stability`.
2. Register it in `default_registry()` in `crates/formats/src/lib.rs`. The order matters: the first plugin that recognises a game takes it, so a specific format goes before a general one.
3. Add a synthetic game to `crates/formats/tests/identity_matrix.rs` and the id to its `matrix!` list. That proves three things: the same text changes no byte, one translation changes only its own file, and row ids do not depend on where the game is.
4. Add `format.desc.<id>` to `en.ts` and `es.ts`: what the player has, not how the file is packed. An icon in `FORMAT_ICONS` (`apps/desktop/src/pages/Welcome.tsx`) is optional.
5. If the plugin writes to the folder in `entry.file_path` and not to the one it is given, add it to `writes_to_entry_tree` in `crates/cli/src/commands/inject.rs`. If it writes Shift-JIS, check `shift_jis_skip_issue` in `crates/core/src/validation.rs`.
6. Update the format list in `docs/ARCHITECTURE.md`.

The WebAssembly loader in `docs/plugin-example` is not a way to add a format yet.

## Add a translation provider

1. Implement `TranslationProvider` in `crates/providers/src/<name>.rs`. A service with an OpenAI-compatible API needs no code of its own, only step 2.
2. In `crates/providers/src/lib.rs`, a service with a key gets an entry in `KEY_GATED_PROVIDERS`. With `compatible_defaults` that is enough; with code of its own it is also registered in `default_registry()`. A service without a key is registered there, and its id goes in `KEYLESS_IDS`.
3. Return `false` from `supports_instructions` if the service takes only the text to translate. Locust then sends no context or instructions with it.
4. Set its requests per minute in `default_requests_per_minute` (`crates/core/src/translation/rate_limit.rs`); the default is 60.
5. In the frontend, add its models to `MODELS` in `apps/desktop/src/pages/settings/ProvidersSection.tsx`, and an OpenAI-compatible name to `COMPATIBLE_PROVIDERS` in `apps/desktop/src/lib/apiError.ts`, so that its errors are translated.

Test against a local mock server (`httpmock`), never the real service.

## Writing tests

| Rule | Why |
|---|---|
| Put a failing test first when you fix a bug, then make it pass. | It proves the test catches the bug. |
| Rust tests write temporary files under `.test-tmp/` in the repository (set in `.cargo/config.toml`). Close every database or file handle before its `TempDir` guard drops. | On Windows an open handle stops the directory from being deleted, and it is left behind. |
| Never mutate process-wide state (environment variables, the current directory) in a test without a lock. Pass the value in instead. | Tests in one binary run in parallel threads and see each other's environment. |
| Name frontend test files `*.test.ts` or `*.test.tsx` under `apps/desktop/src`. | `test:unit` finds them by those patterns; a file named any other way never runs. |
| Set `LOCUST_DATA_DIR` to a scratch folder when you run the CLI or server by hand (`$env:LOCUST_DATA_DIR = "..."` in PowerShell). | Without it Locust uses your real profile, settings and keys. |

To run one test:

```bash
cargo test -p locust-core --lib placeholder                  # unit tests whose name contains "placeholder"
cargo test -p locust-formats --test renpy_loose_plus_rpa     # one integration test file
cd apps/desktop && npx tsx --test src/lib/apiError.test.ts   # one frontend test file
```

### Ignored tests

`cargo test` skips tests marked `#[ignore]`, for example benchmarks, helper processes started by another test, live network calls, and tests that need a real game or a private corpus. [docs/IGNORED-TESTS.md](docs/IGNORED-TESTS.md) lists every one, why it is ignored and how to run it. A new `#[ignore]` must give its reason, `#[ignore = "requires ..."]`; Clippy rejects a bare one.

## Working with games

- **Never point Locust, a test or a script at an original game folder.** Copy the game (or only the files you need) to a scratch folder and work on the copy. Injection writes into the folder it is given.
- Tests that need a real game are ignored by default, read its path from an environment variable such as `LOCUST_REAL_RENPY_COPY`, and fail when it is unset. The injection tests write only into temporary copies; see [docs/IGNORED-TESTS.md](docs/IGNORED-TESTS.md).
- Do not commit game files, extracted text from commercial games, or project databases (`*.locust.db`).

## Archives and encryption

What Locust reads today:

- **Fixed scrambling**, whose key is a constant or can be recovered from the file itself: NScripter `nscript.dat` and `nscr_sec.dat`, YU-RIS YSTB scripts and YPF file names, GsWin DataPack5, and KiriKiri `FE FE` scripts.
- **Not read:** anything that needs a key the files do not contain. Locust does not decrypt encrypted XP3 archives (CxDec, Hxv4): scripts that do not decode as text are skipped. It refuses encrypted Godot PCK files, encrypted Unreal pak records, NScripter's `nscript.___` (its key comes from the game's executable). It also refuses RPG Maker MV/MZ data wrapped by a protection plugin.

How Locust should handle protected archives is under review. Until the maintainer decides, pull requests are on hold if they:

- add decryption keys or key tables;
- read keys out of a game's executable;
- read archives that need such a key;
- add any other new unpacking or deobfuscation.

This hold overrides the "Priority areas" in the README that name NScripter NSA and `nscript.___`, KiriKiri cxdec/Hxv4, exotic YPF schemes and a full Unreal pak index.

## Conventions

| Area | Rule |
|---|---|
| Commits | [Conventional Commits](https://www.conventionalcommits.org/): `fix(patch): ...`, `feat(formats): ...`, `docs: ...`. One logical change per commit, with its tests. |
| Rust | `rustfmt` defaults; Clippy with `-D warnings`. Prefer a few lines of standard library over a new dependency. |
| UI text | Every new user-facing string needs a key in both `apps/desktop/src/lib/i18n/en.ts` and `es.ts`, with the same placeholders. A text with a count needs a `.one` and an `.other` key. |
| Spanish UI text | Address the user as *usted*. Write *copia de seguridad*, not *respaldo*; *inyectar*, not *insertar*; *idioma puente*, not *pivot*. Tests in `i18n.test.ts` check these words. |
| Placeholders | A new placeholder or control-code syntax needs a detector in `crates/core/src/placeholder.rs`; validation only checks what the detectors find. |
| New format plugins | Start as `Experimental`: override `FormatPlugin::stability`, whose default is `Stable`. Ship synthetic fixtures with the tests, never files from a commercial game. |

## Where things live

| Path | What |
|---|---|
| `crates/core` | Database, extraction traits, translation engine, patches, validation |
| `crates/formats` | One plugin per game engine |
| `crates/providers` | Machine-translation providers |
| `crates/server` | Local HTTP/WebSocket API (loopback only) |
| `crates/cli` | The `locust` command |
| `apps/desktop` | Tauri desktop app: React frontend in `src/`, Rust shell in `src-tauri/` |
| `docs/` | Architecture, compatibility and design notes |

## Security issues

Do not open a public issue for a vulnerability. See [SECURITY.md](SECURITY.md).

## License

By contributing you agree that your work is released under the [MIT License](LICENSE), like the rest of the project.
