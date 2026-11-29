# VN dialogue context and Japanese VN engine coverage

Objective: give LLM providers dialogue context (speaker plus neighbouring lines) on every engine, then widen Japanese VN engine coverage for the owner's games in `D:/juegos/VN`.
Branch `feat/vn-dialogue-context` (base `07344b2`); delivery `ask-on-risk`; runner `cargo test --workspace` plus the five gates in `.claude/improvement.md`.

## Specs

- S1. Owner: "contexto de diálogo (hablante + ventana de líneas vecinas para proveedores LLM)". Providers that accept instructions receive, per dialogue record, the neighbouring lines of the same script file in script order. Source-only MT (google, deepl, argos) receives nothing new. Assumption: 3 previous and 1 next line by default, switchable off.
- S2. Owner: "hablante". The speaker of a line reaches the provider on the Japanese VN plugins (kirikiri, yuris, nscripter, tyrano) where the script carries it.
- S3. Owner: "cobertura de motores (decime qué juegos tenés en `D:/juegos/VN` que hoy no abren)" / "hazlo ambos". Games on disk without a working plugin: UBAI Again (Liar-soft `scr.xfl` / `.gsc`), Nozokibeya (GsWin `DataPack5` / `GsSYMBOL5`), Motto Haramase (KiriKiri `scn.xp3`, to confirm). Each gets extract and inject on an owned copy, or a recorded blocker.
- S4. Owner: "hasta que termines y quede al 100% listo, no pares hasta entonces". Each unit closes with the five gates green and its checks observed. Original game files are never modified.

## Tasks

- [x] T1 (S1) inline, commit `dbbca4f`. Core dialogue window: `crates/core/src/translation/dialogue_window.rs`, manager wiring, batching estimate, CLI flag `--dialogue-window`, changelog.
- [ ] T2 (S2) inline. Speaker rows linked to dialogue for kirikiri, tyrano; extraction for nscripter, yuris where the script carries it.
- [ ] T3 (S3) Liar-soft `.xfl` / `.gsc` plugin (UBAI Again).
- [ ] T4 (S3) GsWin `DataPack5` plugin (Nozokibeya).
- [ ] T5 (S3) KiriKiri compiled `.scn` (Motto Haramase), after confirming the container.
- [ ] T6 (S1) Desktop UI switch for the dialogue window.

## Log

- L1 (2026-11-29) Owner, verbatim: "que falta por mejorar? por ejemplo, loas novelas visuales japonesas y asi, hacer el pipeline y asi, haz un anaisis de todo, y que funciona, que se puede mejorar, simplificar, optimizar, y agregar nuevo y asi", then "hazlo ambos, un /goal hasta que termines y quede al 100% listo, no pares hasta entonces".
- L2 (2026-11-29) Baseline on `07344b2`: frontend build ok, unit 1836/0, fmt ok, strict Clippy ok, Rust 3772/0/42 ignored.
- L3 (2026-11-29) Research duel (two independent read-only researchers, same brief) agreed: no script-order column exists (`database/schema.rs:60-74`, `strings.rs:109` sorts ids as text), context is assembled in one place (`translation/manager.rs:1311-1427`), one shared prompt builder (`providers/src/openai.rs:136-165`), the dedup key includes row context (`manager.rs:265`). Decision: compute the window once in core from the DB, natural-order the ids per file, attach it to the request context after dedup so no provider changes. Deviation from both researchers: translation memory stays source-keyed for windowed rows, because bypassing it would disable memory for nearly all dialogue.
- L4 (2026-11-29) T1 evidence: focused tests 4/4; negative control (window size forced to 0 in the manager) fails `dialogue_records_carry_their_script_neighbours_in_script_order`; fmt ok, strict Clippy ok, Rust 3776/0/42 ignored. Risk: none (additive option with a serde default; no provider or stored data changed). Not verified: a live provider run on a real game. Receipt-driven review is off for this clone (`gentle-ai review mode status`: clone_local off), so no review was started.
- L5 (2026-11-29) Format research on scratch copies (`%TEMP%/locust-c1-liar`, `%TEMP%/locust-c1-gswin`; nothing under `D:/juegos` written). Liar-soft: `LB` archive, 40-byte index entries, plain data; `.gsc` has a 36-byte header, command section, string table A (u32 offsets in UTF-16 units plus UTF-16LE pool), tables B and C copied verbatim; opcode 0x51 = message (name index at +18, text index at +22), 0x52 = text only (+18); commands reference strings by index, so a string can grow; all 49 scripts rebuild byte-identical. GsWin: `System.dat` is a `DataPack5` archive of `Scw5.x` scripts; stream codec = XOR with the low byte of the position, then LZSS (4096 window, start 0xFEE); strings are CP932 referenced by table index; ops 0x1a8/0x1a9 messages, 0x1ce choice, 0x1c9 title; all 53 payloads round-trip. Limits: neither game was launched with a rebuilt file; the owner's Nozokibeya `System.dat` is already English (Japanese survives only in scene titles); 6 of 10 Liar-soft choice pairs were not located by the opcode scan.
