# Locust WASM Plugin Development Guide

## Overview

Locust has an experimental loader for external format plugins written in WebAssembly (WASM), meant to add game formats without changing the core codebase. It is not usable yet; see [Status](#status).

## Interface Contract

Your WASM module must export the following functions:

### Required Exports

```
locust_plugin_metadata() -> i32
```
Returns a pointer to a length-prefixed JSON string containing plugin metadata.

```
locust_extract(path_ptr: i32, path_len: i32) -> i32
```
Extracts translatable strings from the given path. Returns pointer to JSON `Vec<StringEntry>`.

```
locust_inject(path_ptr: i32, path_len: i32, entries_ptr: i32, entries_len: i32) -> i32
```
Injects translations back. Returns pointer to JSON `InjectionReport`.

```
locust_alloc(size: i32) -> i32
```
Allocates memory in the WASM module. Returns pointer.

```
locust_free(ptr: i32, size: i32)
```
Frees previously allocated memory.

### Host Imports (provided by Locust)

```
env.locust_log(ptr: i32, len: i32)
```
Logs a UTF-8 string message via the host's tracing system.

## String Encoding

All strings passed between host and WASM use a length-prefixed format:
- First 4 bytes: little-endian u32 length of the string data
- Following bytes: UTF-8 encoded string data

## Metadata Format

```json
{
  "id": "my-format",
  "name": "My Game Format",
  "description": "Handles .xyz files",
  "version": "0.1.0",
  "extensions": [".xyz"],
  "author": "Your Name"
}
```

## Building

Build for `wasm32-unknown-unknown`. The loader provides only the `env.locust_log` import and no WASI functions, so a `wasm32-wasip1` module fails to load with `unknown import: wasi_snapshot_preview1::...`.

```bash
rustup target add wasm32-unknown-unknown
cd docs/plugin-example
cargo build --target wasm32-unknown-unknown --release
```

The module is written to `docs/plugin-example/target/wasm32-unknown-unknown/release/locust_example_plugin.wasm`. This `target` folder is separate from the workspace's own; delete it with `cargo clean` in `docs/plugin-example` when you are done.

## Status

The loader (`crates/core/src/wasm_plugin.rs`) is compiled only with the non-default `wasm-plugins` feature of `locust-core`, and no Locust command or app scans a plugins folder yet, so a `.wasm` file placed anywhere is not loaded.

The loader also gives a module no file access. On `wasm32-unknown-unknown`, `std::fs` calls fail, so the example's `locust_extract` returns an empty list: a plugin cannot read the game files it is given until the host provides an import for that.

To check that a module loads, build the example above, then run from the repository root:

```bash
cargo test -p locust-core --features wasm-plugins --lib test_load_example_wasm_plugin -- --ignored
```
