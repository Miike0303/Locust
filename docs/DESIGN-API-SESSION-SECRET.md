# Design note: per-session secret for the loopback API

Status: **not implemented.** This note records the design for ledger item LO-1
so the owner can decide. Only the two contained fixes below are in the code.

## What is already fixed

- A configuration patch that changes a provider's `base_url` drops the stored
  API key unless the same patch brings a new key. The masked value `***` never
  counts as a new key.
- `providers.<id>.extra.agy_path` (the only value the code runs as a program)
  cannot be changed through `PATCH /api/config`. It is edited in `config.json`.
  The desktop UI never set it.

## What remains

The API listens on loopback with no credential. The Origin and Host guard
stops cross-site and DNS-rebinding requests from browsers, but it does not stop
another local user, and under `locust server` any page served from a localhost
port has an accepted origin. Patch, inject, restore and project routes take
absolute paths from the request, so a caller can act on any path the process can
write.

## Design

- **Who generates it.** The process that owns the server generates 32 random
  bytes at start (OS random source), hex or base64url encoded. It lives in
  memory only and is never written to `config.json`.
- **Desktop shell.** The Tauri shell starts the server in-process, so it already
  knows the secret. It hands it to the frontend through a Tauri command
  (`get_api_session`), never through the URL. The frontend sends it as
  `Authorization: Bearer <secret>` on every `fetch`.
- **`locust server`.** The command prints a URL of the form
  `http://127.0.0.1:7842/#token=<secret>`. The fragment is not sent to any
  server and not logged. The browser UI reads it once, stores it in
  `sessionStorage`, removes it from the address bar, and sends the bearer
  header from then on. `GET /api/health` stays open so launchers can probe it.
- **WebSockets.** Browsers cannot set headers on a WebSocket. The UI first
  calls `POST /api/ws-ticket` (bearer required), receives a single-use ticket
  valid for about 30 seconds, and opens `/ws/...?ticket=<ticket>`. The server
  checks and consumes the ticket during the upgrade.
- **Opt-out.** `locust server --no-auth` (or `LOCUST_API_AUTH=off`) restores
  today's behaviour for scripts that call the API without a token. The server
  prints a warning when it is used. Comparison of the secret is constant-time,
  and a missing or wrong token returns 401 with no detail.
- **Compatibility.** This changes how the browser UI starts and how every
  script calls the API, so it is a protocol change and an owner decision. It
  should be on by default under `locust server`, with the opt-out above.
