# Ignored tests

`cargo test --workspace` skips 43 tests marked `#[ignore]`; a 44th, in `locust-core`, exists only with the `wasm-plugins` feature. None of them is broken or waiting for a fix: each one needs something a normal test run must not depend on. Every `#[ignore]` says why in its attribute, and Clippy's `ignore_without_reason` lint, enabled for every workspace crate in the root `Cargo.toml` and denied in CI through `-D warnings`, keeps it that way.

Run one explicitly with:

```bash
cargo test -p <crate> [--lib | --test <file>] <test_name> -- --ignored --nocapture
```

## Which ones still run in CI

| Group | Count | Runs in CI? |
|---|---|---|
| [Updater signature contract](#updater-signature-contract) | 5 | Yes: the "Verify throwaway updater signatures" step runs `scripts/qa-updater-signatures.py`, which generates disposable signer fixtures and runs them with `--ignored`. |
| [Subprocess entry points](#subprocess-entry-points) | 5 | Four yes, started by a normal parent test; one only with its ignored benchmark parent. |
| [Benchmarks and stress tests](#benchmarks-and-stress-tests) | 15 | No. They measure time or load, and the two WebSocket stress tests can fail on an overloaded machine: each client has a 10-second deadline. |
| [Real games and private corpora](#real-games-and-private-corpora) | 13 | No. They need game files that cannot be committed. |
| [Live services](#live-services) | 4 | No. They call the network or a logged-in account. |
| [Fixture generator](#fixture-generator) | 1 | No. It rewrites a committed fixture on purpose. |
| [Optional WASM plugins](#optional-wasm-plugins) | 1 | No. Compiled only with `--features wasm-plugins`. |

## Updater signature contract

`apps/desktop/src-tauri/tests/updater_signature_contract.rs`: `all_five_manifest_entries_verify`, `altered_payloads_are_rejected`, `wrong_public_key_is_rejected`, `swapped_platform_signatures_are_rejected`, `malformed_base64_is_rejected`.

They need signed fixtures that must never be committed. Run them the way CI does:

```bash
python scripts/qa-updater-signatures.py
```

## Subprocess entry points

These are not tests on their own. A parent test starts the test binary again with `--exact <name> --ignored`. Four parents kill the child or lock against it to test crash recovery and cross-process locks; the benchmark parent runs its child in a fresh process for each pack and apply timing.

| Child | Parent |
|---|---|
| `crates/core/src/injection_transaction_tests.rs` `crash_child` | `real_process_termination_at_transaction_boundaries_recovers_from_disk_only` |
| `crates/core/tests/durable_markers.rs` `marker_update_child` | `killed_marker_writer_leaves_a_complete_discoverable_generation` |
| `crates/formats/src/archive_replace_tests.rs` `lock_child` | `both_plugins_share_core_game_lock_across_processes` |
| `crates/formats/tests/unreal_overlay_ownership.rs` `overlay_lock_child` | `game_root_lock_blocks_nested_native_and_classic_before_writes` |
| `crates/core/tests/patch_compression.rs` `patch_compression_benchmark_child` | `patch_compression_measurements` (itself an ignored benchmark) |

## Benchmarks and stress tests

Run them in release mode (`--release`) when the numbers matter; they print with `--nocapture`.

| Test | What it measures |
|---|---|
| `crates/core/src/database/connection.rs` `w10_database_translation_save_timing_1000` | 1,000 translation saves, NORMAL vs FULL sync |
| `crates/core/src/database/strings/tests.rs` `benchmark_editor_string_pages` | editor page queries on 25k/100k rows |
| `crates/core/src/database/tests.rs` `content_revision_stats_timing_100k` | `get_stats` on 100k rows |
| `crates/core/src/extraction.rs` `measure_indexed_path_union_against_pairwise_reference` | path-identity union vs the pairwise reference |
| `crates/core/src/fuzzy.rs` `fuzzy_prepare_benchmark` | fuzzy-match preparation, 6,000 candidates |
| `crates/core/src/glossary.rs` `benchmark_prepared_glossary_100k_rows_1k_terms` | glossary matching, 100k rows x 1k terms |
| `crates/core/src/translation/w3_glossary_tests.rs` `benchmark_glossary_transactions_100k` | glossary persistence, 100k rows |
| `crates/core/tests/patch_compression.rs` `patch_compression_measurements` | patch compression, three fresh-process trials (see `docs/PATCH-COMPRESSION.md`) |
| `crates/core/tests/workflow_copy_verify.rs` `benchmark_workflow_storage_kernels` | copy/verify kernels; writes about 200 MiB |
| `crates/formats/src/binary_search.rs` `ac_vs_legacy_scan_microbench` | Aho-Corasick vs legacy scan |
| `crates/formats/tests/unreal_iostore_scale.rs` `measure_ten_and_twenty_thousand_locres` | IoStore extraction at 10k/20k LocRes |
| `crates/formats/tests/unreal_iostore_scale.rs` `measure_multiblock_resources` | multi-block IoStore resources |
| `crates/formats/tests/w3_parallel_files.rs` `benchmark_files` | parallel file extraction and injection wall time |
| `crates/server/src/job_ws_tests.rs` `job_ws_finished_replay_stress` | 1,024 finished-job replays, 64 clients |
| `crates/server/src/job_ws_tests.rs` `job_ws_finished_replay_with_pending_ping_stress` | the same with pending Ping frames |

## Real games and private corpora

Each reads its input from an environment variable and fails, instead of passing, when the variable is unset or the folder is missing. **Point them at a copy of the game, never the original.** The injection tests write only into temporary folders: `inject_renpy_real` and `inject_unity_real` also refuse the original folder they know about, and the `inject_direct` tests copy the game files and the project database before using them. A copy is still the only safe habit.

| Test | Variable(s) |
|---|---|
| `crates/formats/tests/real_games.rs` `test_rpgmaker_xp_detect_and_extract` | `LOCUST_REAL_RPGMAKER_XP` (a copy of *Legend of Queen Opala - Origin*) |
| `crates/formats/tests/real_games.rs` `test_sugarcube_html_detect_and_extract` | `LOCUST_REAL_SUGARCUBE` (a copy of *The SUP*) |
| `crates/formats/tests/real_games.rs` `test_renpy_rpa_detect_and_extract` | `LOCUST_REAL_RENPY` (a copy of *FindingCloud9*) |
| `crates/formats/tests/real_unity.rs` `test_unity_oot_extract` | `LOCUST_REAL_UNITY` (a copy of *Out of Touch*; expects over 1,000 strings) |
| `crates/formats/tests/inject_direct.rs` `test_inject_sugarcube_direct` | `LOCUST_REAL_SUGARCUBE_COPY` (a copy of *The SUP*), `LOCUST_REAL_SUGARCUBE_DB` (its project database) |
| `crates/formats/tests/inject_direct.rs` `test_inject_rpgmaker_xp_direct` | `LOCUST_REAL_RPGMAKER_XP_COPY` (a copy of an RPG Maker XP game), `LOCUST_REAL_RPGMAKER_XP_DB` (its project database) |
| `crates/formats/tests/inject_renpy_real.rs` `test_inject_renpy_rpa_replace` | `LOCUST_REAL_RENPY_COPY` |
| `crates/formats/tests/inject_unity_real.rs` `test_inject_unity_direct` | `LOCUST_REAL_UNITY_COPY` |
| `crates/formats/src/renpy.rs` `renpy_add_ids_match_real_tl_corpus` | `LOCUST_RENPY_TL_CORPUS` (Ren'Py games with their `tl/` folders) |
| `crates/formats/tests/dialogic_codec.rs` `installed_corpus_identity_and_marker_reparse` | `LOCUST_DIALOGIC_CORPUS` |
| `crates/formats/tests/godot_pck_index.rs` `optional_g01_index_metadata_only` | `LOCUST_GODOT_PCK_FIXTURE` |
| `crates/formats/tests/rpgmaker_marshal_lossless.rs` `directory_roundtrip_probe` | `MARSHAL_PROBE_DIR` (a scratch copy of an RGSS `Data` folder) |
| `crates/formats/tests/unreal_modern.rs` `real_archives_read_only_extraction_and_small_overlay_roundtrip` | `LOCUST_UNREAL_FIXTURE_DIR` (originals are opened read-only) |

## Live services

| Test | Needs |
|---|---|
| `crates/providers/src/google.rs` `live_google_batch_smoke` | network; free Google endpoint, sends three fixed Japanese strings |
| `crates/providers/tests/google_fast_probe.rs` `google_fast_probe` | network; bounded benchmark, up to 15 minutes |
| `crates/providers/tests/google_sentinel_probe.rs` `google_sentinel_probe` | network; bounded probe, up to 5 minutes |
| `crates/providers/src/antigravity.rs` `live_antigravity_translates_three_japanese_strings` | the Antigravity CLI (`agy`) installed and logged in |

## Fixture generator

`crates/formats/src/kirikiri_scn.rs` `write_identity_matrix_fixture` rewrites `crates/formats/tests/fixtures/kirikiri_scn_minimal.scn`. Run it only when you mean to regenerate that fixture, and commit the result with the change that needed it.

## Optional WASM plugins

`crates/core/src/wasm_plugin.rs` `test_load_example_wasm_plugin` loads the example plugin from `docs/plugin-example`. Build it first, for `wasm32-unknown-unknown`: the loader provides no WASI imports, so a `wasm32-wasip1` build fails to load.

```bash
rustup target add wasm32-unknown-unknown
cd docs/plugin-example && cargo build --target wasm32-unknown-unknown --release && cd ../..
cargo test -p locust-core --features wasm-plugins --lib test_load_example_wasm_plugin -- --ignored
```

The build creates the example's own `docs/plugin-example/target/` folder; remove it afterwards with `cargo clean --manifest-path docs/plugin-example/Cargo.toml`. See [docs/plugin-example/plugin.md](plugin-example/plugin.md) for the plugin interface and its status.
