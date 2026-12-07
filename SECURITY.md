# Security policy

## Reporting a vulnerability

**Please do not open a public issue.** Report it privately through GitHub: open the repository's **Security** tab and choose **Report a vulnerability**. If that button is not available, open an issue that only asks the maintainer for a private contact channel, without any details.

Include:

- what an attacker can do, and what they need (a crafted patch ZIP, a crafted game file, access to the local machine, a malicious web page...);
- the Locust version or commit, and your operating system;
- steps or a file that reproduces it, if you have them.

Reports are answered as soon as possible, but there is no guaranteed response time. Please allow reasonable time for a fix before you publish details.

## Supported versions

| Version | Security fixes |
|---|---|
| `main` and the latest release (0.3.x) | Yes |
| Older releases | No; please update |

The table below describes `main`. Release 0.3.0 predates two of its rows: it accepts plain `http://` patch URLs, and it keeps API keys in `config.json` on every system. Both change in the next release (see the Unreleased section of [CHANGELOG.md](CHANGELOG.md)).

## What is in scope

Locust reads files from games and from patch ZIPs that users download from other people, writes translated files into game folders, and calls translation services with the user's API keys. These are the areas where a report matters most:

| Area | What Locust promises |
|---|---|
| Patch ZIPs | Applying a patch only writes inside the target game folder: absolute paths, drive letters, `..` components and linked folders are refused, sizes are capped, and a backup allows rollback (`locust patch-rollback`). Inside the game folder a patch can replace any file, including programs and scripts that run when the game starts. That is by design: apply patches only from authors you trust. |
| Patch downloads (`locust apply --url`, desktop and server) | Plain `http://` is refused unless explicitly allowed; the URL and every redirect must resolve to public addresses (no loopback, private or link-local), HTTPS-to-HTTP redirects are refused, redirects are limited, and the download size is capped. |
| Game files | Injection writes only inside the selected game folder, or inside the output folder you choose for a translated copy. Before it writes, it backs up the whole selected game (the folder, or the file you chose) to the backup store in Locust's data folder (`backups/`, or the folder named by `LOCUST_BACKUP_ROOT`), even when it writes a translated copy elsewhere. Plan disk space for it. |
| Local API server | Listens on `127.0.0.1` only and has no authentication. It refuses requests whose Host header is not loopback, and browser requests from other origins: the desktop app's server accepts only its own webview (debug builds also the Vite dev server), while `locust server` accepts any page served from this machine. Requests without an Origin header, such as scripts and other programs, are judged by the Host check alone, so any program on this machine, including one run by another user account, can call the API while Locust runs. |
| API keys | On Windows and macOS, moved to the operating system's credential store (Credential Manager, Keychain) for the default profile when the store is available; otherwise they stay in `config.json`. On Linux, and with a custom `--config`, `LOCUST_CONFIG` or `LOCUST_DATA_DIR`, they stay in that profile's `config.json`, which is owner-only on Linux and macOS. The Grok subscription sign-in tokens are kept in `xai-oauth.json` in the data folder on every system. Keys are redacted from the settings the app displays and from provider error messages. |
| Desktop updates | Updates are verified against the project's signing key before they are installed. |

Out of scope:

- vulnerabilities in the games themselves or in third-party translation services;
- what a patch you chose to apply does inside the game folder (see Patch ZIPs above);
- attacks that already require control of the user's account.

## Where your text goes

Translating sends the game text you translate to the provider you pick:

- **Google** (the default in fast mode) uses Google's unofficial web endpoint (`translate.googleapis.com`) with no API key. There is no contract and no privacy commitment for it, and Google may limit or block it at any time.
- **Cloud providers with your key** (DeepL, OpenAI, Claude, DeepSeek, Grok, Gemini) and the subscription sign-ins (`grok-sub`, `antigravity`) send it to that company under your account and its terms.
- **Local providers** send it only to the server whose address you set: Ollama (default `http://localhost:11434`), LM Studio, and Argos (default `http://localhost:5000`). Locust does not include those servers. Argos needs a LibreTranslate-compatible server that you install and run yourself.
- **A provider with its own `base_url`** in the settings sends the text to that address instead. This applies to OpenAI, Claude, DeepSeek, Grok, Gemini, the local providers and any custom OpenAI-compatible entry.

## Checking a download

Download Locust only from the project's GitHub Releases page.

- Release builds for Windows and macOS are **not code-signed** yet. Windows SmartScreen or Smart App Control, and macOS Gatekeeper, may warn about them or block them.
- No checksum file is published with releases, so there is no way yet to check the first file you download.
- After installation, the desktop app checks every update against the project's Ed25519 updater key before installing it. The `.sig` files next to the update packages (`.msi`, `.app.tar.gz`, `.AppImage`) are those signatures.
- The command-line binaries have no signature.
- If your antivirus flags a Locust download, do not turn the antivirus off or allow the file. Open an ordinary issue with the file name, where you downloaded it and the detection name. If the file came from the Releases page, also report it to the antivirus vendor. If you believe a release was tampered with, report it privately as described above.

## Known limitations

The dependency advisories and risks reviewed before the 0.3.0 release, with the reasoning for each, are in [docs/RELEASE-SECURITY-0.3.0.md](docs/RELEASE-SECURITY-0.3.0.md). That document was written for the release owner's review.
