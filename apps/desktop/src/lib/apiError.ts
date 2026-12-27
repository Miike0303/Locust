/**
 * Map stable English backend error bodies to UI catalog keys.
 *
 * The server/Tauri layer still speaks English (`ApiError` is `(StatusCode, String)`).
 * Toasts interpolate `err.message`, so a Spanish UI was showing those sentences raw.
 * Exact-match the messages we own; leave unknown LocustError Display text as-is
 * (wrapped in a localized HTTP frame when a status prefix is present).
 */

import { getLocale, t, type MessageKey } from "./i18n";

/** Mirrors `locust_server::TRANSLATION_IN_FLIGHT_MESSAGE`. */
export const TRANSLATION_IN_FLIGHT_EN =
	"A translation is still running. Wait for it to finish or cancel it before opening another project.";

/** Mirrors `locust_server::PATCH_APPLY_IN_FLIGHT_MESSAGE`. */
export const PATCH_APPLY_IN_FLIGHT_EN =
	"A patch is already being applied to this game folder. Wait for it to finish or cancel it before starting another.";

/** Mirrors `locust_server::PROJECT_BUSY_MESSAGE`. */
export const PROJECT_BUSY_EN =
	"A project operation is still running. Wait for it to finish before opening another project.";

/** Mirrors `locust_server::INJECT_EMPTY_LANGUAGES_MESSAGE`. */
export const INJECT_EMPTY_LANGUAGES_EN =
	"inject requires at least one language (e.g. [\"es\"])";

const EXACT: Record<string, MessageKey> = {
  "glossary entry changed or was deleted since editing began; cancel and reopen the entry to review the latest version": "api.error.glossaryConflict",
  "backup error: cannot record a reference to a missing backup": "api.error.backupReferenceMissing",
  "translation changed since it was loaded": "api.error.translationConflict",
  "Configuration could not be loaded. The existing file is protected. Repair the configuration and restart Locust before saving settings.": "settings.configLoadFailed",
  "cost limit must be finite and non-negative": "api.error.invalidCostLimit",
  "provider error: cost limit must be finite and non-negative": "api.error.invalidCostLimit",
	[TRANSLATION_IN_FLIGHT_EN]: "api.error.translationInFlight",
	[PATCH_APPLY_IN_FLIGHT_EN]: "api.error.patchApplyInFlight",
	[PROJECT_BUSY_EN]: "api.error.projectBusy",
	"The injection was cancelled. The game was not changed.": "api.error.injectionCancelled",
	// `TRANSLATED_ELSEWHERE_MESSAGE` in core.
	"Another Locust program is already translating this project. Wait for it to finish, or stop it there.":
		"api.error.translatedElsewhere",
	[INJECT_EMPTY_LANGUAGES_EN]: "api.error.injectEmptyLanguages",
	"no project open": "api.error.noProjectOpen",
	"project changed while reading; retry": "api.error.projectChanged",
	"another project was opened in another window; nothing was changed": "api.error.otherProjectOpened",
	"path not found": "api.error.pathNotFound",
	"entry not found": "api.error.entryNotFound",
	"validation issue not found": "qa.issueNotFound",
	"job not found": "api.error.jobNotFound",
	"provider not found": "api.error.providerNotFound",
	"patch backup incomplete: no backup found — factory pristine is unrecoverable":
		"api.error.patchBackupMissing",
	"patch error: a Locust patch is already installed; roll it back before applying a patch without a manifest":
		"api.error.patchManifestlessOverlay",
	"One project database can inject only one target language. Use a separate pivot database for each target language.":
		"api.error.injectSingleTargetLanguage",
	cancelled: "api.error.cancelled",
	"zip_path or zip_url required": "api.error.zipSourceRequired",
	"game_path required": "api.error.gamePathRequired",
	"output_path required": "api.error.outputPathRequired",
	"remote zip too large": "api.error.remoteZipTooLarge",
	"patch URL resolves to a private network address; download refused": "api.error.patchUrlPrivate",
	"patch URL redirects to a private network address; download refused": "api.error.patchRedirectPrivate",
	"patch URL redirects from https to http; download refused": "api.error.patchUrlDowngrade",
	"patch URL exceeded the redirect limit; download refused": "api.error.patchRedirectLimit",
	"patch URL has an invalid redirect target; download refused": "api.error.patchRedirectInvalid",
	"patch URL host could not be resolved; download refused": "api.error.patchUrlDns",
	"download produced empty file": "api.error.downloadEmpty",
	"format not detected": "api.error.formatNotDetected",
	"Could not detect game format": "api.error.formatNotDetected",
	"path required for Tauri export": "api.error.exportPathRequired",
	"no strings in project — open a game and extract first": "api.error.noStrings",
	"import file is empty": "api.error.importEmpty",
	"batch too large (max 50000 updates)": "api.error.batchTooLarge",
	"no translated, reviewed, or approved strings — nothing to pack yet. Run translate first.":
		"api.error.nothingToPack",
	"handle not found": "api.error.xaiHandleNotFound",
	// project.rs returns InjectionError; also recognize the exact inner reason.
	"injection error: saved Direct project format is incompatible": "api.error.directFormatIncompatible",
	"saved Direct project format is incompatible": "api.error.directFormatIncompatible",
	// routes/io.rs and the Tauri export command; routes/speakers.rs; server font_patch.rs.
	"no entries to export": "api.error.nothingToExport",
	"speaker not found": "api.error.speakerNotFound",
	"The current project has no translated text. Translate entries before generating a font patch.":
		"api.error.fontPatchNoTranslations",
	"Select a clean game copy or roll back its installed patch before generating a font patch.":
		"api.error.fontPatchPatchedGame",
	"output_path already exists; choose a new file name": "api.error.outputPathExists",
	"game_path must be an existing game directory or file": "api.error.gamePathMustExist",
};

// Match the original line so trimming cannot turn a multiline diagnostic into guidance.
// ProviderError adds its prefix in core/error.rs:14; batch entry-ID errors are bare.
const SINGLE_LINE_EXACT: Record<string, MessageKey> = {
	"legacy patch requires explicit confirmation: zip has no locust-patch.json — pass --confirm-legacy to apply":
		"patch.verify.unconfirmedLegacy",
	"legacy patch requires explicit confirmation: structural-tier patch (no original hashes) requires --confirm-legacy or --force":
		"patch.verify.unconfirmed",
	"patch verification failed: dry-run cannot preview a patch transition that requires rollback; no files changed. Run verify to inspect the incoming version, or apply without dry-run when ready to replace the installed patch.":
		"api.error.patchDryRunReplaces",
    "backup error: Locust cannot confirm that no project still needs this backup": "api.error.backupUnverified",
	"injection error: invalid target language code: use 1 to 35 ASCII letters, digits, '-' or '_'":
		"api.error.invalidTargetLanguageCode",
	"injection error: Replace destination must be a direct child of output_dir":
		"api.error.replaceOutputContainment",
	"injection error: the output folder is inside the game; choose a folder outside it": "api.error.copyInsideGame",
	"provider error: xAI session expired — run `locust auth grok` to log in again": "api.error.grokSessionExpired",
	"provider error: provider request timeout: retry deadline exceeded": "api.error.providerTooSlow",
	"provider error: a text is too long for Google Translate": "api.error.googleTextTooLong",
	"provider error: the model declined to translate this batch": "api.error.providerDeclined",
	"provider error: the answer was too long and was cut off; use a smaller batch size": "api.error.providerAnswerCut",
	"provider error: cannot enforce a cost limit: this provider has no cost estimate": "api.error.unknownProviderCost",
	"provider error: cannot enforce a cost limit: this provider has no valid cost estimate": "api.error.unknownProviderCost",
	"provider error: cannot enforce a cost limit: preceding calls have unknown cost": "api.error.costLimitUnavailable",
	"provider error: cannot enforce a cost limit: observed calls have unknown cost": "api.error.costLimitUnavailable",
	"provider returned mismatched or duplicate entry IDs": "api.error.providerMalformedResponse",
};

// New guidance leaves the existing English diagnostic/HTTP fallback unchanged.
// Match the original body exactly so extra lines cannot become fixed guidance.
const SPANISH_ONLY_EXACT: Record<string, MessageKey> = {
	// core/validation.rs quoted-literal refusal + core/error.rs InjectionError Display.
	"injection error: translation cannot be encoded as Shift-JIS for the declared YU-RIS quoted literal; injection is refused before backup or output; the original game and saved translation remain unchanged":
		"api.error.yurisEncodingRefused",
	"unsupported format: format not detected": "api.error.gameFormatUndetected",
	"the texts of this game are inside its encrypted archive; unpack it into the game folder and move the archive out":
		"api.error.encryptedArchive",
	"unsupported format: the texts of this game are inside its encrypted archive; unpack it into the game folder and move the archive out":
		"api.error.encryptedArchive",
	"patch error: selected backup does not match the recorded injection; reopen Pack to use its original backup":
		"api.error.packBackupMismatch",
	"parse error in xliff: XLIFF parse error: empty or incomplete XLIFF document":
		"api.error.xliffIncomplete",
	"patch error: pristine hashes required but no --pristine path and no valid .locust/backup found":
		"api.error.packPristineRequired",
	"backup error: backup inventory/hash mismatch; restore refused": "api.error.backupRestoreHashMismatch",
	"parse error in xliff: XLIFF parse error: only XLIFF 1.2 is supported": "api.error.xliffVersionUnsupported",
	"patch error: source and existing target must have the same .ttf or .otf extension; web fonts, collections and Unity SDF assets cannot be replaced":
		"api.error.fontExtensionMismatch",
	"output_path must be outside the selected game directory": "api.error.fontPatchOutputInsideGame",
};

type PrefixRule = { prefix: string; key: MessageKey; detail?: boolean; singleLine?: boolean; spanishOnly?: boolean };

// The names of the services that share the OpenAI adapter (`error_name` in openai.rs).
const COMPATIBLE_PROVIDERS = ["OpenAI", "DeepSeek", "Grok (xAI)", "Grok (subscription)", "Google Gemini", "LM Studio (local LLM)", "Custom endpoint"];
const CREDIT_CODES = /credit_balance_exhausted|spend_limit_exceeded|enforced_spend_limit_reached/;
const COMPATIBLE_PATTERN = COMPATIBLE_PROVIDERS.map(name => name.replace(/[()]/g, String.raw`\$&`)).join("|");
const CREDENTIALS = new RegExp(String.raw`^provider error: (${COMPATIBLE_PATTERN}|Claude|DeepL) returned status (?:401(?: Unauthorized)?|403(?: Forbidden)?)(?:: .*)?$`);
const REFUSED = new RegExp(String.raw`^provider error: (${COMPATIBLE_PATTERN}|Claude|DeepL) returned status (402|429|456)(?: [^:]*)?(?:: (.*))?$`);
const RATE_LIMITED = new RegExp(String.raw`^provider error: (?:${COMPATIBLE_PATTERN}|Claude|DeepL|Ollama|Google Translate|Argos) returned status 429(?: Too Many Requests)?(?:: .*)?$`);
// providers/halves.rs `is_too_long`, for a single row.
const TOO_LONG = new RegExp(String.raw`^provider error: (?:${COMPATIBLE_PATTERN}|Claude|Ollama) returned status 400(?: Bad Request)?: .*context(?: length| size|_length)`);
// google.rs `traffic_error`: Google also answers with 503 or a page with a challenge.
const GOOGLE_LIMITED = /^provider error: Google Translate rate limit \([^()]*\)$/;

const PREFIXES: PrefixRule[] = [
    { prefix: "backup error: cannot verify backup references; deletion refused: ", key: "api.error.backupReferencesUnverifiable", singleLine: true },
	// Batch 3: opaque paths/parser diagnostics stay in the existing raw logs.
	{ prefix: "IO error: refusing to overwrite existing file: ", key: "api.error.pivotOutputExists", singleLine: true, spanishOnly: true },
	{ prefix: "IO error: not a Locust project database: ", key: "api.error.invalidProjectDatabase", singleLine: true, spanishOnly: true },
	{ prefix: "patch error: corrupt locust-patch.json: ", key: "api.error.patchManifestCorrupt", singleLine: true, spanishOnly: true },
	{ prefix: "unsafe zip entry: ", key: "api.error.patchUnsafeEntry", singleLine: true, spanishOnly: true },
	// Verified provider Display prefixes. Opaque response bodies belong only in logs.
	...[
		...COMPATIBLE_PROVIDERS.map(name => `provider error: ${name} connection failed: `),
		"provider error: Claude connection failed: ",
		"provider error: DeepL connection failed: ",
		"provider error: Ollama connection failed: ",
		"provider error: Argos connection failed: ",
		"provider error: Google Translate request failed: ",
	].map(prefix => ({ prefix, key: "api.error.providerConnection" as const, singleLine: true })),
	...[
		...COMPATIBLE_PROVIDERS.map(name => `provider error: ${name} malformed response: `),
		"provider error: Claude malformed response: ",
		"provider error: Ollama malformed response: ",
		"provider error: DeepL returned malformed response: ",
		"provider error: Argos returned malformed response: ",
		"provider error: Google Translate returned invalid JSON: ",
		"provider error: could not parse JSON array from response: ",
	].map(prefix => ({ prefix, key: "api.error.providerMalformedResponse" as const, singleLine: true })),
	// Recovery guidance replaces opaque paths and CLI instructions; do not interpolate detail.
	{
		prefix: 'patch error: no injection has been recorded in "',
		key: "api.error.injectionNotRecorded",
	},
	{
		prefix: "patch apply interrupted — run rollback first: ",
		key: "api.error.patchInterrupted",
	},
	// These Display families own only a single original line, before legacy trimming.
	// Verification suffixes can contain long hash/file lists; retain them only in logs.
	{ prefix: "patch verification failed: ", key: "api.error.patchVerificationFailed", singleLine: true },
	{ prefix: "game directory not writable: ", key: "api.error.gameDirNotWritable", singleLine: true },
	{ prefix: "patch already applied: ", key: "api.error.patchAlreadyApplied", singleLine: true },
	{ prefix: "patch downgrade blocked: ", key: "api.error.patchDowngradeBlocked", singleLine: true },
	{ prefix: "format not found: ", key: "api.error.formatNotFound", detail: true },
	{ prefix: "project not found: ", key: "api.error.projectPathNotFound", detail: true },
	{ prefix: "zip_path not found: ", key: "api.error.zipPathNotFound", detail: true },
	{ prefix: "invalid zip_url: ", key: "api.error.invalidZipUrl", detail: true },
	{
		prefix: "only http/https zip_url allowed",
		key: "api.error.zipUrlScheme",
	},
	{ prefix: "download failed: ", key: "api.error.downloadFailed", detail: true },
	{
		prefix: "download HTTP error: ",
		key: "api.error.downloadHttp",
		detail: true,
	},
	{ prefix: "download body: ", key: "api.error.downloadBody", detail: true },
	{
		prefix: "remote zip too large: ",
		key: "api.error.remoteZipTooLargeDetail",
		detail: true,
	},
	{
		prefix: "output file already exists: ",
		key: "api.error.outputExists",
		detail: true,
	},
	{ prefix: "no translated entries", key: "api.error.noTranslatedToPivot" },
	{
		prefix: "unknown export format: ",
		key: "api.error.unknownExportFormat",
		detail: true,
	},
	{
		prefix: "unknown import format: ",
		key: "api.error.unknownImportFormat",
		detail: true,
	},
];

/** Strip optional `123: ` HTTP status prefix from `request()` throws. */
export function parseApiError(raw: string): { status: number | null; body: string } {
	const m = /^(\d{3}):\s*([\s\S]*)$/.exec(raw);
	if (!m) return { status: null, body: raw };
	return { status: Number(m[1]), body: m[2] };
}

/** Owned PO parser family; keep excerpts opaque and line numbers as exact text. */
function malformedPoStringLine(body: string): string | undefined {
	const match = /^parse error in po: line ([1-9][0-9]*): malformed PO string: ([^\r\n]*)$/.exec(body);
	// JS `$` also matches before a final newline; require the entire original body.
	return match?.[0] === body ? match[1] : undefined;
}

/** Bare Tauri diagnostics only; HTTP request() already logs its original body. */
export function isMalformedPoStringError(raw: string): boolean {
	return malformedPoStringLine(raw) !== undefined;
}

// verify.rs compares SemVer strings; expose only bounded, unambiguous version tokens.
const VERSION_TOKEN = String.raw`[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?`;
const DOWNGRADE_VERSIONS = new RegExp(`^patch downgrade blocked: installed (${VERSION_TOKEN}), incoming (${VERSION_TOKEN})$`);

const PATCH_FILES_CHANGED = /^patch verification failed: ([1-9][0-9]*) file\(s\) changed after the patch was installed, as after an update of the game: ([^\r\n]+)\. Nothing was changed\. Force puts back the files from before the patch$/;

const OTHER_PATCH = /^patch verification failed: \(patch_id\): expected ([^\r\n]+), found [^\r\n]+$/;
// The text before the code is in the language of the system. One with a path keeps it.
// 13 and 32 mean something else on the other system, so their English text decides.
const SYSTEM_REFUSAL = /^IO error: (?:[^\r\n"\\/:]+ \(os error (?:5|(32|33))\)|Permission denied \(os error 13\))$/;

const CANNOT_READ_PROJECT = /^IO error: cannot read the project "([^"\r\n]+)": ([^\r\n]+)$/;
/** What SQLite says about the project file. */
const DATABASE_REASONS: Record<string, MessageKey> = {
	"database is locked": "api.error.databaseLocked",
	"database or disk is full": "api.error.databaseFull",
	"attempt to write a readonly database": "api.error.databaseReadOnly",
	"database disk image is malformed": "api.error.databaseDamaged",
};
const UPDATE_HAS_PROJECT = /^IO error: the new version already has a Locust project: "([^"\r\n]+)"\. Close Locust, move that file to another folder and update again$/;
const UPDATE_OTHER_GAME = /^IO error: this is not a version of the same game: ([0-9]+) of the ([1-9][0-9]*) translated texts are in it\. Nothing was changed$/;
const HALF_RESTORED = /^backup error: the restore of backup (\S+) into this game was stopped halfway; restore that backup again\. If it no longer exists, put a clean copy of the game in this folder, or delete "([^"\r\n]+)" to go on with the files as they are$/;
const PATCHED_GAME = /^IO error: a Locust patch is installed in this game: "([^"\r\n]+)" is the file of the patch, not the original one\. [^\r\n]+$/;
const UPDATE_INJECTED = /^IO error: a file of this folder still has the translation that Locust wrote: "([^"\r\n]+)"\. Choose a clean copy of the new version\. Nothing was changed$/;

/** Narrow owned families; IDs/versions are useful, nested diagnostics are not. */
function mapRecoveryDetails(body: string): string | null {
	if (/[\r\n]/.test(body)) return null;
	const references = /^backup error: backup is referenced by ([1-9][0-9]*) project\(s\); release their references before deleting it$/.exec(body);
	if (references?.[0] === body) return t("api.error.backupReferenced", { count: references[1] });
	const changed = PATCH_FILES_CHANGED.exec(body);
	if (changed?.[0] === body) return t("api.error.patchFilesChanged", { count: changed[1], files: changed[2] });
	const other = OTHER_PATCH.exec(body);
	if (other?.[0] === body) return t("patch.verify.otherPatch", { installed: other[1] });
	const refusal = SYSTEM_REFUSAL.exec(body);
	if (refusal?.[0] === body && !body.includes("Broken pipe")) return t(refusal[1] ? "api.error.fileInUse" : "api.error.accessDenied");
	const backup = /^backup error: backup (\S+) has no readable manifest\.json: [^\r\n]+$/.exec(body);
	if (backup?.[0] === body) return t("api.error.backupManifestUnreadable", { id: backup[1] });

	const destination = /^the export destination is [^\r\n]+; choose a different file$/.exec(body);
	if (destination?.[0] === body) return t("api.error.exportDestinationProtected");

	const unreadable = CANNOT_READ_PROJECT.exec(body);
	const reason = DATABASE_REASONS[unreadable ? unreadable[2] : body.replace(/^database error: /, "")];
	if (reason) return t(reason);
	if (unreadable) return t("api.error.projectUnreadable", { path: unreadable[1], reason: unreadable[2] });

	const hasProject = UPDATE_HAS_PROJECT.exec(body);
	if (hasProject?.[0] === body) return t("api.error.updateHasProject", { path: hasProject[1] });
	const otherGame = UPDATE_OTHER_GAME.exec(body);
	if (otherGame?.[0] === body) return t("api.error.updateOtherGame", { found: otherGame[1], count: otherGame[2] });
	const half = HALF_RESTORED.exec(body);
	if (half?.[0] === body) return t("api.error.halfRestored", { id: half[1], path: half[2] });
	const patched = PATCHED_GAME.exec(body);
	if (patched?.[0] === body) return t("api.error.patchedGame", { file: patched[1] });
	const injected = UPDATE_INJECTED.exec(body);
	if (injected?.[0] === body) return t("api.error.updateInjected", { file: injected[1] });

	const versions = DOWNGRADE_VERSIONS.exec(body);
	if (versions?.[0] === body && versions[1].length <= 64 && versions[2].length <= 64) {
		return t("api.error.patchDowngradeVersions", { installed: versions[1], incoming: versions[2] });
	}
	return null;
}

const COPY_EXISTS = /^injection error: output copy already exists: "([^"\r\n]+)"; choose a new output folder to preserve existing files$/;
const COPY_UNFINISHED = /^injection error: output copy is unfinished: "([^"\r\n]+)"; Locust was stopped while it made this copy; if you played it, keep its saved games, then rename or delete the folder and inject again$/;
const DISK_SPACE = /^patch error: not enough free disk space for [^"\r\n]+(?:"([^"\r\n]+)")?: ([0-9]+) bytes needed plus a ([0-9]+) byte reserve, but only ([0-9]+) bytes are free on the target volume$/;

const INJECTED_FILE_CHANGED = /^injection error: source_changed: previously injected file "([^"\r\n]+)" no longer matches its recorded hash\/size; refusing to install new output until that file is restored\. If this folder holds a new version of the game, move the whole folder away, put the new version in its place, open or extract it again and inject$/;

const COPY_OF_INJECTED = /^injection error: Replace copy refused: source file "([^"\r\n]+)" is still owned by a Direct or unknown-mode injection\. [^\r\n]+$/;

const ADD_TO_INJECTED = /^injection error: Add refused: game file "([^"\r\n]+)" holds the text of a Direct injection, [^\r\n]+$/;

/** Reasons to refuse a translated copy. Only the folder of the copy and the sizes are shown. */
function mapCopyRefusal(body: string): string | null {
	const unfinished = COPY_UNFINISHED.exec(body);
	if (unfinished) return t("api.error.copyUnfinished", { path: unfinished[1] });
	const exists = COPY_EXISTS.exec(body);
	if (exists) return t("api.error.copyExists", { path: exists[1] });
	const changed = INJECTED_FILE_CHANGED.exec(body);
	if (changed?.[0] === body) return t("api.error.injectedFileChanged", { file: changed[1] });
	const injected = COPY_OF_INJECTED.exec(body);
	if (injected?.[0] === body) return t("api.error.copyOfInjected", { file: injected[1] });
	const added = ADD_TO_INJECTED.exec(body);
	if (added?.[0] === body) return t("api.error.addToInjected", { file: added[1] });
	const space = DISK_SPACE.exec(body);
	if (space) {
		const gigabytes = (bytes: number) => (bytes / 1024 ** 3).toFixed(1);
		const sizes = { needed: gigabytes(Number(space[2]) + Number(space[3])), free: gigabytes(Number(space[4])) };
		return space[1] ? t("api.error.diskSpaceIn", { ...sizes, path: space[1] }) : t("api.error.diskSpace", sizes);
	}
	return null;
}

/** Owned provider status/amount/count shapes; never interpolate opaque diagnostics. */
function mapProviderFailure(body: string): string | null {
	if (/[\r\n\u2028\u2029]/.test(body)) return null;
	const exact = SINGLE_LINE_EXACT[body];
	if (exact) return t(exact);

	// Rust http::StatusCode Display includes the canonical reason phrase.
	const credentials = CREDENTIALS.exec(body);
	if (credentials?.[1] === "Grok (subscription)") {
		// 403: the plan has no access, or xAI refused the text. A new login does not help.
		return body.includes(" returned status 401") ? t("api.error.grokSessionExpired") : null;
	}
	if (credentials) return t("api.error.providerCredentialsRejected", { name: credentials[1] });
	const [, name, status, detail = ""] = REFUSED.exec(body) ?? [];
	// Other services use the code of OpenAI for limits per minute as well.
	if (status === "402" || status === "456" || CREDIT_CODES.test(detail) || (name === "OpenAI" && detail.includes("insufficient_quota"))) {
		return t("api.error.providerOutOfCredit");
	}
	if (TOO_LONG.test(body)) return t("api.error.providerContext");
	if (RATE_LIMITED.test(body)) return t("api.error.providerRateLimited");
	// A smaller batch would mean more requests.
	if (GOOGLE_LIMITED.test(body)) return t("api.error.googleBlocked");

	const budget = /^cost limit exceeded: estimated \$([0-9]+(?:\.[0-9]+)?) exceeds limit \$([0-9]+(?:\.[0-9]+)?)$/.exec(body);
	if (budget) return t("api.error.costLimitExceeded", { estimated: budget[1], limit: budget[2] });
	if (/^provider error: translation count mismatch: sent [0-9]+ strings, got [0-9]+ back$/.test(body)) {
		return t("api.error.providerMalformedResponse");
	}
	return null;
}

// Owned count-only InjectionError for a refused Replace. Shared with ApiError.key
// so callers can offer recovery without matching localized prose.
const BINARY_SLOT_CAPACITY = /^injection error: ([1-9][0-9]*) translation\(s\) exceed known binary slot capacity; Replace is refused before backup or output; run validation and resolve the capacity issues$/;

function mapBody(body: string, originalBody: string): string | null {
	// Owned count-only InjectionError; do not trim away added lines or accept prose.
	const capacity = BINARY_SLOT_CAPACITY.exec(originalBody);
	if (capacity?.[0] === originalBody) {
		return t("api.error.binarySlotCapacity", { count: capacity[1] });
	}

	const provider = mapProviderFailure(originalBody) ?? mapCopyRefusal(originalBody);
	if (provider) return provider;

	if (getLocale() === "es") {
		const guidance = SPANISH_ONLY_EXACT[originalBody];
		if (guidance) return t(guidance);
	}

	const exact = EXACT[body];
	if (exact) return t(exact);

	const recovery = mapRecoveryDetails(originalBody);
	if (recovery) return recovery;

	for (const rule of PREFIXES) {
		if (rule.spanishOnly && getLocale() !== "es") continue;
		const candidate = rule.singleLine ? originalBody : body;
		if (rule.singleLine && /[\r\n\u2028\u2029]/.test(candidate)) continue;
		if (candidate.startsWith(rule.prefix)) {
			if (rule.detail) {
				const detail = candidate.slice(rule.prefix.length);
				return t(rule.key, { detail });
			}
			return t(rule.key);
		}
	}
	return null;
}

/**
 * Turn a raw HTTP/Tauri error string into a UI-locale message.
 * Activity logs should keep the raw string; toasts should use this.
 */
export function localizeApiError(raw: string): string {
	// Strip only request()'s frame, before legacy trimming can hide extra text/newlines.
	const originalBody = raw.replace(/^\d{3}: /, "");
	const poLine = malformedPoStringLine(originalBody);
	// English retains its existing bare diagnostic or HTTP frame byte-for-byte.
	if (poLine !== undefined && getLocale() === "es") {
		return t("api.error.poMalformedString", { line: poLine });
	}

	const trimmed = raw.trim();
	if (!trimmed) return trimmed;

	const { status, body } = parseApiError(trimmed);
	const mapped = mapBody(body, originalBody);
	if (mapped) return mapped;

	if (status != null) {
		return t("api.error.http", { status: String(status), body });
	}
	return body;
}

/** Keep the existing backend message identity when localizing an error for the UI. */
export class ApiError extends Error {
	readonly key: MessageKey | undefined;
	/** Original transport diagnostic, including any HTTP status frame. */
	readonly raw: string;

	constructor(raw: string) {
		super(localizeApiError(raw));
		this.name = "ApiError";
		this.raw = raw;
		const originalBody = raw.replace(/^\d{3}: /, "");
		this.key = SINGLE_LINE_EXACT[originalBody]
			?? SPANISH_ONLY_EXACT[originalBody]
			?? EXACT[parseApiError(raw.trim()).body]
			?? (BINARY_SLOT_CAPACITY.test(originalBody) ? "api.error.binarySlotCapacity" : undefined)
			?? (DISK_SPACE.test(originalBody) ? "api.error.diskSpace" : undefined)
			?? (COPY_UNFINISHED.test(originalBody) ? "api.error.copyUnfinished" : undefined)
			?? (COPY_OF_INJECTED.test(originalBody) ? "api.error.copyOfInjected" : undefined)
			?? (ADD_TO_INJECTED.test(originalBody) ? "api.error.addToInjected" : undefined)
			?? (INJECTED_FILE_CHANGED.test(originalBody) ? "api.error.injectedFileChanged" : undefined);
	}
}

/** Refusals before the first write that keep the words of the backend. */
const EARLY_REFUSAL = /^(\d{3}: )?\w+ error: (game busy: |an installed patch operation is unfinished; recover that patch before injecting|game changed while staging .*; no output installed)/;

/** The backend refused an injection into the game itself, which is as it was. */
export function isGameRefusal(error: unknown): boolean {
	return error instanceof ApiError &&
		(error.key === "api.error.diskSpace" || error.key === "api.error.injectedFileChanged" || EARLY_REFUSAL.test(error.raw));
}

/** HTTP 200 health responses carry diagnostics rather than translated UI text. */
export interface ProviderHealthPayload {
  ok: boolean;
  message: string;
  message_key?: string;
}
export interface ProviderHealthResult {
  ok: boolean;
  message: string;
  rawMessage: string;
}

// Only health guidance keys are trusted; arbitrary server keys are not UI copy.
const HEALTH_MESSAGE_KEYS: readonly MessageKey[] = [
  "providers.healthCheckTimedOut",
  "providers.healthHealthy",
  "providers.healthProviderMissing",
  "providers.healthOllamaStopped",
  "providers.healthLmStudioStopped",
  "providers.healthArgosStopped",
  "providers.healthModelMissing",
  "providers.healthCheckFailed",
];

export function normalizeProviderHealth(payload: ProviderHealthPayload): ProviderHealthResult {
  const rawMessage = payload.message;
  const recognizedKey = HEALTH_MESSAGE_KEYS.find(key => key === payload.message_key);
  let key: MessageKey = recognizedKey ?? "providers.healthCheckFailed";
  if (!recognizedKey) {
    if (payload.ok) key = "providers.healthHealthy";
    else if (rawMessage === "provider not found") key = "providers.healthProviderMissing";
    else if (rawMessage.startsWith("provider error: Ollama is not running at ")) key = "providers.healthOllamaStopped";
    else if (rawMessage.startsWith("provider error: LM Studio (local LLM) health check failed: ")) key = "providers.healthLmStudioStopped";
    else if (rawMessage.startsWith("provider error: Argos is not running at ")) key = "providers.healthArgosStopped";
    else if (/^provider error: Model '[^\r\n]+' not found in Ollama\. Run: ollama pull [^\r\n]+$/.test(rawMessage)) key = "providers.healthModelMissing";
  }
  return { ok: payload.ok, message: t(key), rawMessage };
}

/** The server no longer has the job: it ended a while ago. */
export function jobIsMissing(error: unknown): boolean {
  const raw = error instanceof ApiError ? error.raw : error instanceof Error ? error.message : String(error);
  const { status, body } = parseApiError(raw);
  return status === 404 || (status === null && body.trim() === "job not found");
}
