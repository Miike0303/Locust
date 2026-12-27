import assert from "node:assert/strict";
import { after, before, test } from "node:test";
import { useLogStore } from "../stores/logStore";
import {
	ApiError,
	INJECT_EMPTY_LANGUAGES_EN,
	localizeApiError,
	parseApiError,
	PATCH_APPLY_IN_FLIGHT_EN,
	PROJECT_BUSY_EN,
	TRANSLATION_IN_FLIGHT_EN,
} from "./apiError";
import { getLocale, setLocale, t } from "./i18n";

test("backup reference refusal localizes the project count in EN and ES", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		const expected = locale === "es"
			? "No se puede eliminar la copia de seguridad: 2 proyecto(s) aún la necesitan. Libere sus referencias antes de eliminarla."
			: "Cannot delete backup: 2 project(s) still need it. Release their references before deleting it.";
		for (const prefix of ["", "409: "]) {
			assert.equal(localizeApiError(`${prefix}backup error: backup is referenced by 2 project(s); release their references before deleting it`), expected);
		}
		assert.equal(localizeApiError("backup error: cannot record a reference to a missing backup"), locale === "es"
			? "La copia de seguridad necesaria para registrar esta inyección ya no existe. Revise el estado de recuperación antes de volver a intentarlo."
			: "The backup needed to record this injection no longer exists. Review recovery status before trying again.");
	}
});

test("unverifiable backup references explain refused deletion in EN and ES", () => {
    for (const locale of ["en", "es"] as const) {
        setLocale(locale);
        const expected = locale === "es"
            ? "No se puede eliminar la copia de seguridad porque no se pueden verificar sus referencias. Revise los metadatos de origen, las bases de datos de los proyectos y el índice de referencias antes de volver a intentarlo."
            : "Cannot delete backup because its references cannot be verified. Check the origin metadata, project databases, and reference index before trying again.";
        for (const frame of ["", "500: "]) {
            for (const detail of ["unreadable origin", "file is not a database"]) {
                assert.equal(localizeApiError(`${frame}backup error: cannot verify backup references; deletion refused: ${detail}`), expected);
            }
        }
    }
});

// core/validation.rs's fixed refusal (no source/target prose) + core/error.rs Display.
const yurisEncodingRefusal = "injection error: translation cannot be encoded as Shift-JIS for the declared YU-RIS quoted literal; injection is refused before backup or output; the original game and saved translation remain unchanged";
test("a read that met another project asks to try again in EN and ES", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		assert.equal(localizeApiError("409: project changed while reading; retry"), locale === "es"
			? "El proyecto cambió durante la lectura. Inténtelo de nuevo."
			: "The project changed while it was being read. Try again.");
	}
});

test("a project that another Locust program translates is explained in EN and ES", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const frame of ["", "409: "]) {
			const message = localizeApiError(`${frame}Another Locust program is already translating this project. Wait for it to finish, or stop it there.`);
			assert.equal(message, locale === "es"
				? "Otro programa de Locust ya está traduciendo este proyecto. Espere a que termine o deténgalo allí."
				: "Another Locust program is already translating this project. Wait for it to finish, or stop it there.");
		}
	}
});

test("inject language and output containment errors have EN/ES guidance", () => {
	const cases = [
		["invalid target language code: use 1 to 35 ASCII letters, digits, '-' or '_'", "api.error.invalidTargetLanguageCode"],
		["Replace destination must be a direct child of output_dir", "api.error.replaceOutputContainment"],
	] as const;
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const [reason, key] of cases) {
			for (const frame of ["", "500: "]) {
				const error = new ApiError(`${frame}injection error: ${reason}`);
				assert.equal(error.key, key);
				assert.equal(error.message, t(key));
			}
		}
	}
});
const yurisEncodingGuidance = {
	en: "The translation cannot be represented in Shift-JIS for the declared YU-RIS quoted literal. Injection was refused before backup or output creation; the original game and saved translation remain unchanged. Run Validate and review encoding issues. Use a supported target language; do not remove accents to force injection. This does not enable Unicode in the game.",
	es: "La traducción no se puede representar en Shift-JIS para el literal entre comillas de YU-RIS declarado. Se rechazó la inyección antes de crear copias de seguridad o archivos de salida; el juego original y la traducción guardada permanecen intactos. Ejecute Validar y revise los problemas de codificación. Use un idioma de destino compatible; no elimine los acentos para forzar la inyección. Esto no habilita Unicode en el juego.",
};

test("YU-RIS encoding refusal gives exact Spanish guidance for bare Tauri and HTTP messages", () => {
	setLocale("es");
	for (const frame of ["", "500: "]) {
		assert.equal(localizeApiError(frame + yurisEncodingRefusal), yurisEncodingGuidance.es);
		const error = new ApiError(frame + yurisEncodingRefusal);
		assert.equal(error.message, yurisEncodingGuidance.es);
		assert.equal(error.key, "api.error.yurisEncodingRefused");
	}
});

test("ApiError retains the original diagnostic additively across existing message and key semantics", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const raw of [yurisEncodingRefusal, `500: ${yurisEncodingRefusal}`, "404: no project open", "unknown diagnostic  \n", "500: unknown diagnostic  \n"]) {
			const error = new ApiError(raw);
			assert.equal(error.raw, raw);
			assert.equal(error.name, "ApiError");
			assert.equal(error.message, localizeApiError(raw));
			assert.equal(error.key, raw.includes(yurisEncodingRefusal)
				? "api.error.yurisEncodingRefused" : raw === "404: no project open" ? "api.error.noProjectOpen" : undefined);
		}
	}
});

test("YU-RIS encoding guidance retains English fallback and has matching EN/ES catalog copy", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		// Lookup also checks copy parity without extending the English mapping policy.
		assert.equal(t("api.error.yurisEncodingRefused"), yurisEncodingGuidance[locale]);
	}
	setLocale("en");
	assert.equal(localizeApiError(yurisEncodingRefusal), yurisEncodingRefusal);
	assert.equal(localizeApiError(`500: ${yurisEncodingRefusal}`), `Server error 500: ${yurisEncodingRefusal}`);
});

test("YU-RIS encoding near-misses, whitespace and multiline messages preserve shared fallback without side effects", () => {
	const bodies = [
		yurisEncodingRefusal + " extra", "prefix: " + yurisEncodingRefusal,
		yurisEncodingRefusal.replace("injection error: ", ""),
		yurisEncodingRefusal.replace("Shift-JIS", "UTF-8"),
		yurisEncodingRefusal.replace("YU-RIS quoted literal", "YU-RIS caption"),
		yurisEncodingRefusal.replace("remain unchanged", "were changed"),
		"encoding error: unknown synthetic diagnostic",
		" " + yurisEncodingRefusal, yurisEncodingRefusal + " ",
		...["\n", "\r", "\r\n", "\u2028", "\u2029"].flatMap(line => [
			yurisEncodingRefusal + line, line + yurisEncodingRefusal, yurisEncodingRefusal + line + "opaque",
		]),
	];
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		const state = useLogStore.getState();
		for (const body of bodies) {
			assert.equal(localizeApiError(body), body.trim());
			assert.equal(localizeApiError(`500: ${body}`), `${locale === "es" ? "Error del servidor" : "Server error"} 500: ${body.trim()}`);
			assert.equal(new ApiError(body).key, undefined);
			assert.equal(new ApiError(`500: ${body}`).key, undefined);
		}
		assert.equal(getLocale(), locale);
		assert.equal(useLogStore.getState(), state, "localization must not write activity state");
	}
});

const manifestlessOverlayError = "patch error: a Locust patch is already installed; roll it back before applying a patch without a manifest";
for (const locale of ["en", "es"] as const) {
	test(`manifestless overlay refusal gives Patch window rollback guidance in ${locale}`, () => {
		setLocale(locale);
		const expected = locale === "es"
			? "Ya hay un parche de Locust instalado. Use Revertir en la ventana Parche antes de aplicar un parche sin manifiesto."
			: "A Locust patch is already installed. Use Rollback in the Patch window before applying a patch without a manifest.";
		for (const raw of [manifestlessOverlayError, `400: ${manifestlessOverlayError}`]) {
			assert.equal(localizeApiError(raw), expected);
			const error = new ApiError(raw);
			assert.equal(error.message, expected);
			assert.equal(error.key, "api.error.patchManifestlessOverlay");
		}
	});

	test(`manifestless overlay mapping is exact in ${locale}`, () => {
		setLocale(locale);
		for (const raw of [
			`${manifestlessOverlayError} extra`,
			`extra: ${manifestlessOverlayError}`,
			manifestlessOverlayError.replace("without a manifest", "with a manifest"),
			"patch error: unrelated diagnostic",
		]) {
			assert.equal(localizeApiError(raw), raw);
			assert.equal(localizeApiError(`400: ${raw}`),
				`${locale === "es" ? "Error del servidor" : "Server error"} 400: ${raw}`);
			assert.equal(new ApiError(raw).key, undefined);
		}
	});
}

const capacityError = (count: string) =>
	`injection error: ${count} translation(s) exceed known binary slot capacity; Replace is refused before backup or output; run validation and resolve the capacity issues`;
for (const locale of ["en", "es"] as const) {
	test(`known capacity refusal maps only the exact count-only diagnostic in ${locale}`, () => {
		setLocale(locale);
		for (const count of ["1", "27", "9007199254740993"]) {
			const expected = locale === "en"
				? `${count} translation(s) exceed known binary slot capacity. The translated copy was refused before backup or output creation. Run Validate and resolve the capacity issues.`
				: `${count} traducción(es) superan la capacidad conocida de los espacios binarios. Se rechazó la copia traducida antes de crear copias de seguridad o archivos de salida. Ejecute Validar y resuelva los problemas de capacidad.`;
			for (const frame of ["", "422: "]) {
				assert.equal(localizeApiError(frame + capacityError(count)), expected);
				assert.equal(new ApiError(frame + capacityError(count)).message, expected);
			}
		}
	});

	test(`capacity near-misses and prose-bearing errors retain existing fallback in ${locale}`, () => {
		setLocale(locale);
		const raw = capacityError("2");
		for (const body of [
			...["0", "02", "-2", "+2", "2.5", "N", "private source / translated prose"].map(capacityError),
			`prefix: ${raw}`, raw.replace("Replace", "Add"), raw.replace("known binary", "binary"),
			`${raw}; source: private source; translation: private translation`,
			...['\n', '\r\n', '\u2028', '\u2029'].flatMap(line => [raw + line, raw + line + "opaque", line + raw]),
		]) {
			assert.equal(localizeApiError(body), body.trim());
			assert.equal(localizeApiError(`422: ${body}`),
				`${locale === "en" ? "Server error" : "Error del servidor"} 422: ${body.trim()}`);
		}
	});
}

// parseApiError
assert.deepEqual(parseApiError("409: hello"), { status: 409, body: "hello" });
assert.deepEqual(parseApiError("no project open"), {
	status: null,
	body: "no project open",
});

// Spanish UI: known bodies must not stay English
setLocale("es");
assert.equal(
	localizeApiError(`409: ${TRANSLATION_IN_FLIGHT_EN}`),
	"Todavía hay una traducción en curso. Espere a que termine o cancélela, y vuelva a intentarlo.",
);
assert.equal(
	localizeApiError(PATCH_APPLY_IN_FLIGHT_EN),
	"Ya se está aplicando un parche a esta carpeta de juego. Espere a que termine o cancélelo antes de iniciar otro.",
);
assert.equal(
	localizeApiError(`409: ${PROJECT_BUSY_EN}`),
	"Todavía hay una operación de proyecto en curso. Espere a que termine antes de abrir otro proyecto.",
);
assert.equal(localizeApiError("404: no project open"), "No hay ningún proyecto abierto.");
assert.equal(localizeApiError("path not found"), "No se encontró la ruta.");
assert.equal(localizeApiError("project not found: C:\\Games\\Old"), "No se encontró la ruta: C:\\Games\\Old");
assert.equal(
	localizeApiError("422: format not detected"),
	"No se pudo detectar el formato del juego.",
);
assert.equal(
	localizeApiError("422: the texts of this game are inside its encrypted archive; unpack it into the game folder and move the archive out"),
	"Los textos de este juego están dentro de su archivo cifrado (Game.rgss3a, .rgss2a o .rgssad). Desempaquételo en la carpeta del juego con otra herramienta, saque el archivo de la carpeta y vuelva a abrir el juego.",
);
assert.equal(
	localizeApiError("format not found: wolf-rpg"),
	"Formato no encontrado: wolf-rpg",
);
assert.equal(
	localizeApiError("409: output file already exists: C:\\a.locust.db"),
	"El archivo de salida ya existe: C:\\a.locust.db",
);
assert.equal(
	localizeApiError(`400: ${INJECT_EMPTY_LANGUAGES_EN}`),
	"La inyección necesita al menos un idioma (por ejemplo es).",
);
assert.equal(
	localizeApiError("no strings in project — open a game and extract first"),
	"Este proyecto no tiene cadenas — abra un juego y extraiga primero.",
);
assert.equal(
	localizeApiError("no translated entries in C:\\x.locust.db to pivot from"),
	t("api.error.noTranslatedToPivot"),
);
assert.equal(localizeApiError("import file is empty"), "El archivo de importación está vacío.");
assert.equal(
	localizeApiError("unknown export format: csv"),
	"Formato de exportación desconocido: csv. Use po o xliff.",
);
assert.equal(
	localizeApiError("unknown import format: yaml"),
	"Formato de importación desconocido: yaml. Use po o xliff.",
);
assert.equal(
	localizeApiError("handle not found"),
	"Ese inicio de sesión de xAI caducó o no se encontró. Vuelva a iniciar sesión.",
);

// Unknown bodies keep the English detail but get a Spanish frame
assert.equal(
	localizeApiError("500: weird backend detail"),
	"Error del servidor 500: weird backend detail",
);

// Negative: English locale still returns English for the same body
setLocale("en");
assert.equal(
	localizeApiError(`409: ${TRANSLATION_IN_FLIGHT_EN}`),
	"A translation is still running. Wait for it to finish or cancel it, and try again.",
);
assert.equal(localizeApiError(PROJECT_BUSY_EN), PROJECT_BUSY_EN);
assert.equal(
	localizeApiError(INJECT_EMPTY_LANGUAGES_EN),
	"Inject needs at least one language (for example es).",
);
assert.equal(localizeApiError("no project open"), "No project is open.");
assert.equal(
	localizeApiError("unknown export format: csv"),
	"Unknown export format: csv. Use po or xliff.",
);
assert.equal(
	localizeApiError("handle not found"),
	"That xAI login session expired or was not found. Start login again.",
);

// Mirrors the owned Display/server messages, including the CLI-oriented pack suffix.
const recoveryErrors = [
	{
		name: "missing injection recording",
		body: 'patch error: no injection has been recorded in "C:\\fixtures\\project.locust.db". `locust patch` packs exactly ' +
			'the files a recorded injection wrote — never a list guessed from the database. Run ' +
			'`locust inject "C:\\fixtures\\game" -P "C:\\fixtures\\project.locust.db" --direct -l es` first, then re-run patch.',
		en: "No injection has been recorded for this project. Inject the translation first, then create the patch in Patch → Pack.",
		es: "No hay ninguna inyección registrada para este proyecto. Inyecte la traducción primero y después cree el parche en Parche → Empaquetar.",
	},
	{
		name: "interrupted patch application",
		body: "patch apply interrupted — run rollback first: run patch-rollback first",
		en: "Patch application was interrupted. Roll back the patch before applying it again.",
		es: "La aplicación del parche se interrumpió. Revierta el parche antes de volver a aplicarlo.",
	},
	{
		name: "missing patch backup",
		body: "patch backup incomplete: no backup found — factory pristine is unrecoverable",
		en: "No patch backup was found. Locust cannot restore the original game files.",
		es: "No se encontró ninguna copia de seguridad del parche. Locust no puede restaurar los archivos originales del juego.",
	},
	{
		name: "missing provider",
		body: "provider not found",
		en: "Provider not found. Choose another provider or configure its API key in Settings.",
		es: "No se encontró el proveedor. Seleccione otro proveedor o configure su clave API en Ajustes.",
	},
	{
		name: "multiple injection target languages",
		body: "One project database can inject only one target language. Use a separate pivot database for each target language.",
		en: "One project database can inject only one target language. Use a separate pivot database for each target language.",
		es: "Una base de datos de proyecto solo puede inyectar un idioma de destino. Use un proyecto puente con su propia base de datos para cada idioma de destino.",
	},
] as const;

for (const recovery of recoveryErrors) {
	for (const locale of ["es", "en"] as const) {
		test(`${recovery.name} shows desktop guidance for bare and HTTP errors in ${locale}`, () => {
			setLocale(locale);
			assert.equal(localizeApiError(recovery.body), recovery[locale]);
			for (const status of [400, 409, 500]) {
				assert.equal(localizeApiError(`${status}: ${recovery.body}`), recovery[locale]);
			}
		});
	}
}

const recoveryPrefixes = [
	{ prefix: 'patch error: no injection has been recorded in "', recovery: recoveryErrors[0] },
	{ prefix: "patch apply interrupted — run rollback first: ", recovery: recoveryErrors[1] },
];

test("recovery prefix guidance never interpolates opaque paths, CLI commands or other suffixes", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const { prefix, recovery } of recoveryPrefixes) {
			for (const suffix of [String.raw`C:\fixtures\日本語\$&\{detail}" --direct`, "opaque\nsecond line", "$' $$ $`"]) {
				assert.equal(localizeApiError(`${prefix}${suffix}`), recovery[locale]);
				assert.equal(localizeApiError(`500: ${prefix}${suffix}`), recovery[locale]);
			}
		}
	}
});

test("near-miss recovery messages retain unknown-error fallback in both locales", () => {
	const nearMisses = [
		...recoveryErrors.map(({ body }) => `extra prefix: ${body}`),
		...recoveryErrors.slice(2).map(({ body }) => `${body} extra detail`),
		String.raw`patch error: no injection has been recorded in C:\fixtures\project.locust.db`,
		'patch error: no injection has been recorded for "project.locust.db"',
		'no injection has been recorded in "project.locust.db"',
		"patch apply interrupted - run rollback first: run patch-rollback first",
		"patch apply interrupted — run recovery first: run patch-rollback first",
		"patch apply interrupted — run rollback first",
		"patch apply interrupted — run rollback first:",
		"patch backup incomplete: interrupted apply has no valid backup/manifest.json — refusing",
		"patch backup incomplete: no backup found — pristine is unrecoverable",
		"provider not found: example",
		"provider not configured: example",
		"Provider not found",
		recoveryErrors[4].body.replace("only one", "multiple"),
		"weird backend detail",
	];
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const raw of nearMisses) {
			assert.equal(localizeApiError(raw), raw);
			assert.equal(localizeApiError(`400: ${raw}`),
				`${locale === "es" ? "Error del servidor" : "Server error"} 400: ${raw}`);
			assert.equal(new ApiError(raw).key, undefined);
		}
	}
});

// Verified against core error.rs and the corresponding construction sites.
const secondBatchErrors = [
	{
		name: "patch verification mismatch",
		body: `patch verification failed: data/Actors.json: expected ${"a".repeat(64)}, found ${"b".repeat(64)}`,
		en: "The selected game files do not match what the patch expects. The game or version may be different, or the files may already be modified. Check the game folder, or use Force only if you are sure.",
		es: "Los archivos del juego seleccionado no coinciden con los que espera el parche. Puede tratarse de otro juego o versión, o de archivos ya modificados. Compruebe la carpeta del juego o use Forzar solo si está seguro.",
	},
	{
		name: "unwritable game directory",
		body: String.raw`game directory not writable: C:\Program Files\Game (IO error: Access is denied. (os error 5))`,
		en: "Locust cannot write to the game folder. Close the game, check folder permissions, or move the game out of protected folders such as Program Files.",
		es: "Locust no puede escribir en la carpeta del juego. Cierre el juego, compruebe los permisos de la carpeta o mueva el juego fuera de carpetas protegidas como Program Files.",
	},
	{
		name: "damaged backup manifest",
		body: "backup error: backup 20261009_120000_fixture has no readable manifest.json: JSON error: EOF while parsing a value at line 1 column 0",
		en: "Backup 20261009_120000_fixture is damaged and cannot be restored. It is listed in Settings → Data.",
		es: "La copia de seguridad 20261009_120000_fixture está dañada y no se puede restaurar. Figura en Ajustes → Datos.",
	},
	{
		name: "protected export destination",
		body: "the export destination is the project database itself; choose a different file",
		en: "The chosen export file is the project database or one of its companion files. Choose a different file name.",
		es: "El archivo elegido para exportar es la base de datos del proyecto o uno de sus archivos auxiliares. Elija otro nombre de archivo.",
	},
	{
		name: "incompatible saved Direct project format",
		body: "injection error: saved Direct project format is incompatible",
		en: "The saved Direct project format is incompatible. Locust cannot resume this project with the selected format.",
		es: "El formato del proyecto guardado con inyección directa es incompatible. Locust no puede reanudar este proyecto con el formato seleccionado.",
	},
	{
		name: "patch already installed",
		body: "patch already applied: fixture@1.0.0",
		en: "This patch is already installed. Roll it back before reinstalling it, or use Force.",
		es: "Este parche ya está instalado. Reviértalo antes de volver a instalarlo o use Forzar.",
	},
	{
		name: "patch downgrade",
		body: "patch downgrade blocked: installed 2.0.0, incoming 1.0.0",
		en: "A newer patch version is installed (2.0.0); the selected version is 1.0.0. Roll back the installed patch before installing an older version.",
		es: "Hay una versión más reciente del parche instalada (2.0.0); la versión seleccionada es 1.0.0. Revierta el parche instalado antes de instalar una versión anterior.",
	},
] as const;

for (const recovery of secondBatchErrors) {
	for (const locale of ["es", "en"] as const) {
		test(`${recovery.name} shows second-batch guidance for bare and HTTP errors in ${locale}`, () => {
			setLocale(locale);
			assert.equal(localizeApiError(recovery.body), recovery[locale]);
			for (const status of [400, 409, 500]) {
				assert.equal(localizeApiError(`${status}: ${recovery.body}`), recovery[locale]);
			}
		});
	}
}

const secondBatchPrefixes = [
	{ prefix: "patch verification failed: ", recovery: secondBatchErrors[0] },
	{ prefix: "game directory not writable: ", recovery: secondBatchErrors[1] },
	{ prefix: "patch already applied: ", recovery: secondBatchErrors[5] },
];

const downgradeGuidance = {
	en: "A newer patch version is installed. Roll back the installed patch before installing an older version.",
	es: "Hay una versión más reciente del parche instalada. Revierta el parche instalado antes de instalar una versión anterior.",
};

test("second-batch prefixes hide opaque and long diagnostic suffixes in both locales", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const { prefix, recovery } of secondBatchPrefixes) {
			for (const suffix of [String.raw`C:\fixtures\日本語\$&\{detail}`, "opaque; ".repeat(200), "$' $$ $`"]) {
				assert.equal(localizeApiError(`${prefix}${suffix}`), recovery[locale]);
				assert.equal(localizeApiError(`500: ${prefix}${suffix}`), recovery[locale]);
			}
		}
	}
});

test("damaged backup guidance preserves non-space IDs literally but hides manifest diagnostics", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const id of ["fixture", "20261009_120000_abc-def", "$&$$$`$'{id}", "日本語"]) {
			const expected = locale === "es"
				? `La copia de seguridad ${id} está dañada y no se puede restaurar. Figura en Ajustes → Datos.`
				: `Backup ${id} is damaged and cannot be restored. It is listed in Settings → Data.`;
			for (const detail of [String.raw`IO error: C:\fixtures\$&\manifest.json`, "opaque".repeat(200)]) {
				const raw = `backup error: backup ${id} has no readable manifest.json: ${detail}`;
				assert.equal(localizeApiError(raw), expected);
				assert.equal(localizeApiError(`500: ${raw}`), expected);
			}
		}
	}
});

test("export database and all SQLite companion-file destinations show the same guidance", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const target of ["the project database itself", ...["-wal", "-shm", "-journal"].map(suffix =>
			`the project database's SQLite ${suffix} sidecar`)]) {
			const raw = `the export destination is ${target}; choose a different file`;
			assert.equal(localizeApiError(raw), secondBatchErrors[3][locale]);
			assert.equal(localizeApiError(`400: ${raw}`), secondBatchErrors[3][locale]);
		}
		assert.equal(localizeApiError("saved Direct project format is incompatible"), secondBatchErrors[4][locale]);
		assert.equal(localizeApiError("409: saved Direct project format is incompatible"), secondBatchErrors[4][locale]);
	}
});

test("Direct-format exact rules retain error identity and reject added prefixes, suffixes or line breaks", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const body of [secondBatchErrors[4].body, "saved Direct project format is incompatible"]) {
			for (const frame of ["", "409: "]) {
				const error = new ApiError(`${frame}${body}`);
				assert.equal(error.key, "api.error.directFormatIncompatible");
				assert.equal(error.message, secondBatchErrors[4][locale]);
				// Like every exact rule, surrounding whitespace is trimmed; other additions are not.
				for (const nearMiss of [`extra prefix: ${body}`, `${body}: opaque`, `${body}\nsecond line`]) {
					assert.equal(new ApiError(`${frame}${nearMiss}`).key, undefined);
				}
			}
		}
	}
});

test("downgrade guidance shows only reliably extracted short versions, including prerelease and build tokens", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const [installed, incoming] of [["2.0.0", "1.0.0"], ["2.1.0-beta.2+build.7", "2.1.0-alpha.1+build.3"]]) {
			const raw = `patch downgrade blocked: installed ${installed}, incoming ${incoming}`;
			const expected = locale === "es"
				? `Hay una versión más reciente del parche instalada (${installed}); la versión seleccionada es ${incoming}. Revierta el parche instalado antes de instalar una versión anterior.`
				: `A newer patch version is installed (${installed}); the selected version is ${incoming}. Roll back the installed patch before installing an older version.`;
			assert.equal(localizeApiError(raw), expected);
			assert.equal(localizeApiError(`409: ${raw}`), expected);
		}
		for (const suffix of [
			"installed unknown, incoming opaque",
			"installed 2.0.0, incoming 1.0.0; opaque extra detail",
			"installed 2.0.0, incoming 1.0.0, incoming 0.9.0",
			"installed , incoming 1.0.0",
			String.raw`installed C:\fixtures\$&, incoming {incoming}`,
			`installed 2.0.0+${"a".repeat(100)}, incoming 1.0.0`,
			`installed 2.0.0, incoming 1.0.0+${"a".repeat(100)}`,
		]) {
			const raw = `patch downgrade blocked: ${suffix}`;
			assert.equal(localizeApiError(raw), downgradeGuidance[locale]);
			assert.equal(localizeApiError(`409: ${raw}`), downgradeGuidance[locale]);
		}
	}
});

test("second-batch extra prefixes, incomplete shapes and multiline diagnostics stay unmatched", () => {
	const nearMisses = [
		...secondBatchErrors.map(({ body }) => `extra prefix: ${body}`),
		// Exact rules trim surrounding whitespace (legacy behavior); only the line-owned families reject it.
		...secondBatchErrors.filter(({ body }) => body !== secondBatchErrors[4].body).map(({ body }) => ` ${body}`),
		...secondBatchPrefixes.flatMap(({ prefix }) => [prefix.trimEnd(), prefix.replace(": ", " - ") + "opaque"]),
		"patch downgrade blocked:installed 2.0.0, incoming 1.0.0",
		"patch downgrade blocked:",
		"backup error: backup fixture has no readable manifest.json",
		"backup error: backup fixture has no readable manifest.json:opaque",
		"backup error: backup fixture with spaces has no readable manifest.json: opaque",
		"backup error: backup  has no readable manifest.json: opaque",
		"backup error: backup fixture has no readable manifest.txt: opaque",
		"backup error: backup fixture has no readable manifest.json: ",
		"the export destination is the project database itself",
		"the export destination is ; choose a different file",
		"the export destination is the project database itself; choose another file",
		`${secondBatchErrors[3].body} extra detail`,
		`${secondBatchErrors[4].body}: extra detail`,
		"saved Direct project format is incompatible: extra detail",
		...secondBatchErrors.flatMap(({ body }) => [
			`${body}\nsecond line`, `${body}\rsecond line`,
			...(body === secondBatchErrors[4].body ? [] : [`${body}\n`, `${body}\r\n`]),
		]),
		"backup error: backup fixture has no readable manifest.json: first\nsecond",
		"the export destination is first\nsecond; choose a different file",
	];
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const raw of nearMisses) {
			assert.equal(localizeApiError(raw), raw.trim(), `${locale} bare: ${JSON.stringify(raw)}`);
			assert.equal(localizeApiError(`400: ${raw}`),
				`${locale === "es" ? "Error del servidor" : "Server error"} 400: ${raw.trim()}`,
				`${locale} HTTP: ${JSON.stringify(raw)}`);
			assert.equal(new ApiError(raw).key, undefined);
			assert.equal(new ApiError(`400: ${raw}`).key, undefined);
		}
	}
});

// Batch 3 keeps the existing English fallback and localizes only owned Spanish guidance.
const batch3Errors: readonly {
	name: string; body: string; es: string; nearMiss: string; prefix?: string;
}[] = [
	{
		name: "Tauri format detection failure",
		body: "unsupported format: format not detected",
		es: "No se pudo detectar el formato del juego. Compruebe la carpeta o el archivo seleccionado, o seleccione el formato manualmente.",
		nearMiss: "unsupported format: format not detected for this file",
	},
	{
		name: "encrypted RPG Maker archive",
		body: "unsupported format: the texts of this game are inside its encrypted archive; unpack it into the game folder and move the archive out",
		es: "Los textos de este juego están dentro de su archivo cifrado (Game.rgss3a, .rgss2a o .rgssad). Desempaquételo en la carpeta del juego con otra herramienta, saque el archivo de la carpeta y vuelva a abrir el juego.",
		nearMiss: "unsupported format: the texts of this game are inside its encrypted archive",
	},
	{
		name: "existing pivot output",
		body: String.raw`IO error: refusing to overwrite existing file: C:\private\pivot.locust.db`,
		prefix: "IO error: refusing to overwrite existing file: ",
		es: "Ya existe un archivo en el destino del proyecto puente. Elija otro nombre o ubicación para guardar la nueva base de datos.",
		nearMiss: "IO error: refusing to overwrite existing directory: private",
	},
	{
		name: "invalid project database",
		body: String.raw`IO error: not a Locust project database: C:\private\other.locust.db`,
		prefix: "IO error: not a Locust project database: ",
		es: "El archivo seleccionado no es una base de datos de proyecto de Locust válida. Seleccione el archivo .locust.db del proyecto.",
		nearMiss: "IO error: not a Locust project database backup: private",
	},
	{
		name: "corrupt patch manifest",
		body: "patch error: corrupt locust-patch.json: expected value at line 1 column 1",
		prefix: "patch error: corrupt locust-patch.json: ",
		es: "El manifiesto del parche está dañado o no es válido. Vuelva a descargar el parche o solicite una copia válida a su autor.",
		nearMiss: "patch error: corrupt other.json: opaque",
	},
	{
		name: "unsafe patch entry",
		body: "unsafe zip entry: ../private/file.txt",
		prefix: "unsafe zip entry: ",
		es: "El parche contiene una ruta de archivo no segura y se ha rechazado. Solicite un parche válido a su autor.",
		nearMiss: "unsafe zip entries: ../private/file.txt",
	},
	{
		name: "pack backup selection mismatch",
		body: "patch error: selected backup does not match the recorded injection; reopen Pack to use its original backup",
		es: "La copia de seguridad seleccionada no corresponde a la inyección registrada. Cierre y vuelva a abrir Parche → Empaquetar para usar la copia de seguridad original de esa inyección.",
		nearMiss: "patch error: selected backup does not match the recorded injection; reopen Apply to use its original backup",
	},
	{
		name: "incomplete XLIFF document",
		body: "parse error in xliff: XLIFF parse error: empty or incomplete XLIFF document",
		es: "El archivo XLIFF está vacío o incompleto. Exporte un archivo XLIFF 1.2 completo y vuelva a importarlo.",
		nearMiss: "parse error in xliff: XLIFF parse error: empty or complete XLIFF document",
	},
	{
		name: "missing pristine files for packing",
		body: "patch error: pristine hashes required but no --pristine path and no valid .locust/backup found",
		es: "No se encontraron archivos originales válidos para calcular los hashes del parche. Seleccione una copia limpia del juego o una copia de seguridad válida en Parche → Empaquetar.",
		nearMiss: "patch error: pristine hashes required but no --pristine path and no valid .locust/backup found yet",
	},
	{
		name: "backup restore hash mismatch",
		body: "backup error: backup inventory/hash mismatch; restore refused",
		es: "Los archivos de la copia de seguridad no coinciden con su inventario o sus hashes. Se rechazó la restauración. Use otra copia de seguridad o una copia limpia del juego.",
		nearMiss: "backup error: backup inventory/hash mismatch; packing refused",
	},
	{
		name: "unsupported XLIFF version",
		body: "parse error in xliff: XLIFF parse error: only XLIFF 1.2 is supported",
		es: "La versión del archivo XLIFF no es compatible. Exporte el archivo como XLIFF 1.2 y vuelva a importarlo.",
		nearMiss: "parse error in xliff: XLIFF parse error: only XLIFF 2.0 is supported",
	},
	{
		name: "font extension mismatch",
		body: "patch error: source and existing target must have the same .ttf or .otf extension; web fonts, collections and Unity SDF assets cannot be replaced",
		es: "La fuente de reemplazo y la del juego deben tener la misma extensión .ttf u .otf. Seleccione una fuente compatible; no se admiten fuentes web, colecciones ni recursos SDF de Unity.",
		nearMiss: "patch error: source and existing target must have different .ttf or .otf extensions; web fonts, collections and Unity SDF assets cannot be replaced",
	},
	{
		name: "font patch output inside game",
		body: "output_path must be outside the selected game directory",
		es: "El destino del parche de fuentes está dentro de la carpeta del juego. Elija una ubicación fuera de esa carpeta para guardar el ZIP.",
		nearMiss: "output_path must be inside the selected game directory",
	},
];

for (const mapping of batch3Errors) {
	test(`batch 3 ${mapping.name}: Spanish guidance, unchanged English and near-miss fallback`, () => {
		for (const locale of ["es", "en"] as const) {
			setLocale(locale);
			for (const frame of ["", "400: ", "409: ", "500: "]) {
				const fallback = (body: string) => frame
					? `${locale === "es" ? "Error del servidor" : "Server error"} ${frame}${body}`
					: body;
				const raw = frame + mapping.body;
				const expected = locale === "es" ? mapping.es : fallback(mapping.body);
				assert.equal(localizeApiError(raw), expected);
				assert.equal(new ApiError(raw).message, expected);
				assert.equal(localizeApiError(frame + mapping.nearMiss), fallback(mapping.nearMiss));
				assert.equal(new ApiError(frame + mapping.nearMiss).key, undefined);
				if (!mapping.prefix) {
					assert.equal(localizeApiError(`${raw} extra`), fallback(`${mapping.body} extra`));
				}
			}
		}
	});
}

test("batch 3 prefixes hide opaque suffixes only in Spanish and reject every line separator", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const mapping of batch3Errors) {
			if (!mapping.prefix) continue;
			for (const suffix of [String.raw`C:\private\日本語\$&\{detail}`, "hash; ".repeat(200), "$' $$ $`"]) {
				const body: string = mapping.prefix + suffix;
				assert.equal(localizeApiError(body), locale === "es" ? mapping.es : body.trim());
				assert.equal(localizeApiError(`400: ${body}`), locale === "es" ? mapping.es : `Server error 400: ${body.trim()}`);
			}
		}
		for (const mapping of batch3Errors) {
			for (const line of ["\n", "\r", "\r\n", "\u2028", "\u2029"]) {
				for (const body of [mapping.body + line, line + mapping.body, mapping.body + line + "opaque"]) {
					assert.equal(localizeApiError(body), body.trim());
					assert.equal(localizeApiError(`400: ${body}`),
						`${locale === "es" ? "Error del servidor" : "Server error"} 400: ${body.trim()}`);
				}
			}
		}
	}
});

// Verified Display templates: providers/{openai,claude,deepl,ollama,google,argos}.rs,
// xai_oauth.rs:346, core/error.rs:20 and core/translation.rs:527,1394-1419,1562,2333.
const providerGuidance = {
	credentials: {
		en: (name: string) => `${name} rejected the API key. Check it in Settings → Providers.`,
		es: (name: string) => `${name} rechazó la clave API. Revísela en Ajustes → Proveedores.`,
	},
	rate: {
		en: "The provider is limiting requests. Wait and retry, or lower the batch size in Settings → Translation Defaults.",
		es: "El proveedor está limitando las solicitudes. Espere y vuelva a intentarlo, o reduzca el tamaño del lote en Ajustes → Valores predeterminados de traducción.",
	},
	network: {
		en: "Could not reach the provider. Check your connection. For Ollama, Argos or LM Studio, make sure the local server is running.",
		es: "No se pudo conectar con el proveedor. Compruebe su conexión. Si usa Ollama, Argos o LM Studio, compruebe que el servidor local esté en funcionamiento.",
	},
	blocked: {
		en: "Google is refusing requests from this connection for now. Wait an hour or more and retry, or choose another provider.",
		es: "Google rechaza por ahora las solicitudes de esta conexión. Espere una hora o más y vuelva a intentarlo, o elija otro proveedor.",
	},
	slow: {
		en: "The provider did not answer in time. Retry, or lower the batch size in Settings → Translation Defaults.",
		es: "El proveedor no respondió a tiempo. Vuelva a intentarlo o reduzca el tamaño del lote en Ajustes → Valores predeterminados de traducción.",
	},
	malformed: {
		en: "The provider returned an unusable answer. Retry, lower the batch size, or try another model or provider.",
		es: "El proveedor devolvió una respuesta que no se puede utilizar. Vuelva a intentarlo, reduzca el tamaño del lote o pruebe otro modelo o proveedor.",
	},
	budget: {
		en: "The cost limit cannot be enforced because cost information is unavailable. Remove the cost limit or choose a provider with cost estimates.",
		es: "No se puede aplicar el límite de coste porque falta información sobre los costes. Quite el límite de coste o elija un proveedor con estimaciones de coste.",
	},
};
const opaqueProviderDetails = ["", "opaque diagnostic", String.raw`<html>C:\日本語\$& {error} $' $$</html>`, "opaque; ".repeat(200)];
const compatibleProviders = ["OpenAI", "DeepSeek", "Grok (xAI)", "Google Gemini", "LM Studio (local LLM)", "Custom endpoint"];
const malformedProviderPrefixes = [
	...[...compatibleProviders, "Grok (subscription)", "Claude", "Ollama"].map(name => `provider error: ${name} malformed response: `),
	...["DeepL", "Argos"].map(name => `provider error: ${name} returned malformed response: `),
	"provider error: Google Translate returned invalid JSON: ",
	"provider error: could not parse JSON array from response: ",
];
const connectionProviderPrefixes = [
	...[...compatibleProviders, "Grok (subscription)", "Claude", "DeepL", "Ollama", "Argos"].map(name => `provider error: ${name} connection failed: `),
	"provider error: Google Translate request failed: ",
];
const grokExpired = "provider error: xAI session expired — run `locust auth grok` to log in again";
const providerTimeout = "provider error: provider request timeout: retry deadline exceeded";
const costReasons = [
	"preceding calls have unknown cost", "this provider has no valid cost estimate",
	"this provider has no cost estimate", "observed calls have unknown cost",
];
const mismatchedIds = "provider returned mismatched or duplicate entry IDs";

for (const locale of ["en", "es"] as const) {
	const check = (raw: string, expected: string) => {
		assert.equal(localizeApiError(raw), expected, `${locale} bare: ${JSON.stringify(raw)}`);
		assert.equal(localizeApiError(`500: ${raw}`), expected, `${locale} HTTP: ${JSON.stringify(raw)}`);
	};
	test(`provider credentials reject only owned 401/403 forms and hide bodies in ${locale}`, () => {
		setLocale(locale);
		for (const name of [...compatibleProviders, "Claude", "DeepL"]) {
			for (const status of ["401", "403", "401 Unauthorized", "403 Forbidden"]) {
				for (const suffix of ["", ...opaqueProviderDetails.map(detail => `: ${detail}`)]) {
					check(`provider error: ${name} returned status ${status}${suffix}`, providerGuidance.credentials[locale](name));
				}
			}
		}
	});
	test(`a text that is too long is explained in ${locale}`, () => {
		setLocale(locale);
		const context = locale === "es"
			? "El texto no cabe en el contexto del modelo. Cargue el modelo con un contexto mayor o elija otro modelo."
			: "The text does not fit in the context of the model. Load the model with a larger context, or choose another model.";
		check("provider error: LM Studio (local LLM) returned status 400 Bad Request: loaded with context length of only 4096 tokens", context);
		check("provider error: Custom endpoint returned status 400 Bad Request: exceeds the available context size", context);
		assert.notEqual(localizeApiError("provider error: LM Studio (local LLM) returned status 400 Bad Request: no model"), context);
		check("provider error: a text is too long for Google Translate", locale === "es"
			? "Un texto es demasiado largo para Google Translate. Tradúzcalo a mano o con otro proveedor."
			: "A text is too long for Google Translate. Translate it by hand or with another provider.");
	});
	test(`Grok session expiry gives desktop sign-in guidance in ${locale}`, () => {
		setLocale(locale);
		check(grokExpired, locale === "es"
			? "La sesión de Grok caducó. Vuelva a iniciar sesión en Ajustes → Proveedores."
			: "Your Grok session expired. Sign in again in Settings → Providers.");
		assert.equal(localizeApiError("provider error: Grok (subscription) returned status 401 Unauthorized: opaque"), localizeApiError(grokExpired));
		assert.notEqual(localizeApiError("provider error: Grok (subscription) returned status 403 Forbidden: opaque"), localizeApiError(grokExpired));
	});
	test(`provider rate limits hide bodies and suggest smaller batches in ${locale}`, () => {
		setLocale(locale);
		for (const name of [...compatibleProviders, "Grok (subscription)", "Claude", "DeepL", "Ollama", "Google Translate", "Argos"]) {
			for (const status of ["429", "429 Too Many Requests"]) {
				for (const suffix of ["", ...opaqueProviderDetails.map(detail => `: ${detail}`)]) {
					check(`provider error: ${name} returned status ${status}${suffix}`, providerGuidance.rate[locale]);
				}
			}
		}
	});
	test(`an account without credit is not shown as a rate limit in ${locale}`, () => {
		setLocale(locale);
		const expected = locale === "es"
			? "El proveedor indica que la cuenta no tiene saldo o alcanzó su límite de gasto. Compruebe la cuenta en el sitio web del proveedor."
			: "The provider says that the account has no credit left or reached its spending limit. Check the account on the provider's website.";
		for (const raw of [
			"DeepSeek returned status 402 Payment Required: opaque",
			"DeepL returned status 456 <unknown status code>: ",
			'OpenAI returned status 429 Too Many Requests: { "error": { "type": "insufficient_quota" } }',
			"OpenAI returned status 429 Too Many Requests: project_spend_limit_exceeded",
			"Claude returned status 429 Too Many Requests: retry after 9 s: enforced_spend_limit_reached",
		]) check(`provider error: ${raw}`, expected);
		for (const status of ["429 Too Many Requests", "503 Service Unavailable", "traffic challenge"]) {
			check(`provider error: Google Translate rate limit (429/503 or traffic challenge; status ${status})`, providerGuidance.blocked[locale]);
		}
		check("provider error: Custom endpoint returned status 429 Too Many Requests: insufficient_quota", providerGuidance.rate[locale]);
	});
	test(`a refused translated copy is explained in ${locale}`, () => {
		setLocale(locale);
		const [inside, space] = locale === "es"
			? ["La carpeta de salida está dentro del juego. Elija una carpeta fuera de él, por ejemplo la que contiene el juego.",
				"No hay suficiente espacio libre en el disco: se necesitan 14.0 GB y hay 2.5 GB libres."]
			: ["The output folder is inside the game. Choose a folder outside it, for example the one that contains the game.",
				"There is not enough free disk space: 14.0 GB are needed and 2.5 GB are free."];
		check("injection error: the output folder is inside the game; choose a folder outside it", inside);
		check("patch error: not enough free disk space for the translated copy: 13958643712 bytes needed plus a 1073741824 byte reserve, but only 2684354560 bytes are free on the target volume", space);
		check('patch error: not enough free disk space for the backup of the game in "C:\\Users\\Ana\\backups": 13958643712 bytes needed plus a 1073741824 byte reserve, but only 2684354560 bytes are free on the target volume', locale === "es"
			? "No hay suficiente espacio libre en el disco de C:\\Users\\Ana\\backups: se necesitan 14.0 GB y hay 2.5 GB libres."
			: "There is not enough free disk space for C:\\Users\\Ana\\backups: 14.0 GB are needed and 2.5 GB are free.");
	});
	test(`a copy of a game with a Direct injection is explained in ${locale}`, () => {
		setLocale(locale);
		check('injection error: Replace copy refused: source file "game/script.rpy" is still owned by a Direct or unknown-mode injection. Restore the original backup first (locust backups, then locust restore-backup <id>, with --dry-run to see what it would replace, saved games included), or use a fresh pristine game copy. To revise in place, use Direct with the project DB that recorded the injection. No new backup or output has been created.', locale === "es"
			? "Los archivos del juego ya tienen una inyección directa (por ejemplo, game/script.rpy), y una copia partiría del texto traducido. Para corregir la traducción, use Directo. Para crear una copia, restaure antes la copia de seguridad de esa inyección o abra una copia limpia del juego."
			: "The files of the game already have a Direct injection (for example, game/script.rpy), and a copy would start from the translated text. To correct the translation, use Direct. To create a copy, first restore the backup of that injection or open a clean copy of the game.");
	});
	test(`adding a language to a game with a Direct injection is explained in ${locale}`, () => {
		setLocale(locale);
		check('injection error: Add refused: game file "game/script.rpy" holds the text of a Direct injection, and an added language needs the original text. Restore the original backup first (locust backups, then locust restore-backup <id>, with --dry-run to see what it would replace, saved games included), or use a fresh pristine game copy. No new backup or output has been created.', locale === "es"
			? "Los archivos del juego ya tienen una inyección directa (por ejemplo, game/script.rpy), y un idioma añadido necesita el texto original. Restaure antes la copia de seguridad de esa inyección o abra una copia limpia del juego. Después, añada cada idioma."
			: "The files of the game already have a Direct injection (for example, game/script.rpy), and an added language needs the original text. First restore the backup of that injection or open a clean copy of the game. Then add each language.");
	});
	test(`provider timeout and connections give local-server guidance in ${locale}`, () => {
		setLocale(locale);
		check(providerTimeout, providerGuidance.slow[locale]);
		for (const prefix of connectionProviderPrefixes) {
			for (const detail of opaqueProviderDetails) check(prefix + detail, providerGuidance.network[locale]);
		}
	});
	test(`cost limits preserve amounts and recognize all four enforcement reasons in ${locale}`, () => {
		setLocale(locale);
		for (const [estimated, limit] of [["1.2345", "0.5000"], ["9007199254740993.2500", "0.0000"]]) {
			check(`cost limit exceeded: estimated $${estimated} exceeds limit $${limit}`, locale === "es"
				? `El coste estimado ($${estimated}) supera el límite de coste ($${limit}). Aumente o quite el límite de coste, o elija un proveedor con estimaciones de coste.`
				: `Estimated cost ($${estimated}) exceeds the cost limit ($${limit}). Raise or remove the cost limit, or choose a provider with cost estimates.`);
		}
		for (const reason of costReasons) {
			const expected = reason.startsWith("this provider has no ")
				? (locale === "es"
					? "No se conoce el precio de este modelo. Escríbalo en Ajustes → Proveedores → Políticas de modelos, elija otro modelo o quite el límite de presupuesto."
					: "The price of this model is not known. Enter it in Settings → Providers → Model policies, choose another model, or remove the budget limit.")
				: providerGuidance.budget[locale];
			check(`provider error: cannot enforce a cost limit: ${reason}`, expected);
		}
		assert.equal(new ApiError("provider error: cannot enforce a cost limit: this provider has no cost estimate").key, "api.error.unknownProviderCost");
	});
	test(`refused and cut answers say what to do in ${locale}`, () => {
		setLocale(locale);
		check("provider error: the model declined to translate this batch", locale === "es"
			? "El modelo se negó a traducir este lote. Traduzca esos textos a mano o pruebe otro modelo o proveedor."
			: "The model declined to translate this batch. Translate these strings by hand, or try another model or provider.");
		check("provider error: the answer was too long and was cut off; use a smaller batch size", locale === "es"
			? "La respuesta era demasiado larga y quedó cortada. Reduzca el tamaño del lote en Ajustes → Valores predeterminados de traducción."
			: "The answer was too long and was cut off. Lower the batch size in Settings → Translation Defaults.");
	});
	test(`malformed provider output hides diagnostic bodies in ${locale}`, () => {
		setLocale(locale);
		for (const prefix of malformedProviderPrefixes) {
			for (const detail of opaqueProviderDetails) check(prefix + detail, providerGuidance.malformed[locale]);
		}
		check("provider error: translation count mismatch: sent 12 strings, got 0 back", providerGuidance.malformed[locale]);
		check(mismatchedIds, providerGuidance.malformed[locale]);
	});
}

const providerSamples = [
	"provider error: OpenAI returned status 401", "provider error: Claude returned status 403 Forbidden: opaque",
	"provider error: Argos returned status 429 Too Many Requests", grokExpired, providerTimeout,
	...connectionProviderPrefixes.map(prefix => prefix + "opaque"),
	...malformedProviderPrefixes.map(prefix => prefix + "opaque"),
	...costReasons.map(reason => `provider error: cannot enforce a cost limit: ${reason}`),
	"cost limit exceeded: estimated $1.2345 exceeds limit $0.5000",
	"provider error: translation count mismatch: sent 12 strings, got 0 back", mismatchedIds,
];
test("provider near misses and unknown diagnostics retain fallback in both locales", () => {
	const nearMisses = [
		...providerSamples.map(raw => `extra prefix: ${raw}`),
		...providerSamples.map(raw => ` ${raw}`),
		"provider error: Other returned status 401", "provider error: openai returned status 401",
		"provider error: Ollama returned status 401", "provider error: Google Translate returned status 403",
		"provider error: OpenAI returned status 4010", "provider error: Claude returned status 4030: opaque",
		"provider error: OpenAI returned status 401 Forbidden", "provider error: Claude returned status 401 Unauthorized extra",
		"provider error: OpenAI returned status 4290", "provider error: Other returned status 429",
		"provider error: OpenAI returned status 500: opaque", "provider error: OpenAI health check returned status 401",
		"provider error: OpenAI returned status 401:opaque", "provider error: OpenAI returned status 429 Nope",
		grokExpired + " extra", grokExpired.replace("—", "-"), providerTimeout + ": opaque",
		"provider error: Other connection failed: opaque", "provider error: OpenAI connection failed:opaque",
		"provider error: Google Translate request failed", "provider error: Other malformed response: opaque",
		"provider error: OpenAI malformed response:opaque", "provider error: Google returned invalid JSON: opaque",
		"provider error: cannot enforce a cost limit: unknown reason",
		...costReasons.map(reason => `provider error: cannot enforce a cost limit: ${reason} extra`),
		"cost limit exceeded: estimated $NaN exceeds limit $1.0000", "cost limit exceeded: estimated $-1.0000 exceeds limit $1.0000",
		"cost limit exceeded: estimated $1.0000 exceeds limit $0.0000 extra",
		"provider error: translation count mismatch: sent -1 strings, got 2 back",
		"provider error: translation count mismatch: sent N strings, got M back",
		"provider error: translation count mismatch: sent 1 strings, got 2 back extra", mismatchedIds + " extra",
		"provider error: something new", "unrelated diagnostic",
	];
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const raw of nearMisses) {
			assert.equal(localizeApiError(raw), raw.trim(), JSON.stringify(raw));
			assert.equal(localizeApiError(`500: ${raw}`), `${locale === "es" ? "Error del servidor" : "Server error"} 500: ${raw.trim()}`, JSON.stringify(raw));
		}
	}
});
test("provider rules reject embedded and final line breaks before legacy trimming", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const sample of providerSamples) {
			for (const newline of ["\n", "\r", "\r\n", "\u2028", "\u2029"]) {
				for (const raw of [sample + newline, sample + newline + "opaque", newline + sample]) {
					assert.equal(localizeApiError(raw), raw.trim(), JSON.stringify(raw));
					assert.equal(localizeApiError(`500: ${raw}`), `${locale === "es" ? "Error del servidor" : "Server error"} 500: ${raw.trim()}`, JSON.stringify(raw));
				}
			}
		}
	}
});

const excerpts = ['"unterminated', String.raw`"$& C:\games\日本語\dialog.po`, '"café" extra', ""];
const poError = (line: string, excerpt: string) =>
	`parse error in po: line ${line}: malformed PO string: ${excerpt}`;
const spanishGuidance = (line: string) =>
	`Texto entre comillas no válido en el archivo PO, línea ${line}. Compruebe las comillas de apertura y cierre.`;
const unrelatedErrors = [
	"weird backend detail", "IO error: file unavailable",
	"parse error in xliff: line 2: malformed PO string: quote",
	"parse error in po2: line 2: malformed PO string: quote",
	"parse error in PO: line 2: malformed PO string: quote",
	"parse error in po: line 2: invalid msgstr: quote",
	...["0", "-1", "01", "+1"].map(line => poError(line, "quote")),
	`prefix ${poError("2", "quote")}`, ` ${poError("2", "quote")}`,
	poError("2", "first\nsecond"), poError("2", "first\rsecond"),
	`${poError("2", "quote")}\n`, `${poError("2", "quote")}\r\n`,
];

test("Spanish PO failures show the exact line and quote guidance without opaque excerpts", () => {
	setLocale("es");
	for (const line of ["1", "27", "9007199254740993"]) {
		for (const excerpt of excerpts) {
			const raw = poError(line, excerpt);
			assert.equal(localizeApiError(raw), spanishGuidance(line));
			assert.equal(localizeApiError(`400: ${raw}`), spanishGuidance(line));
		}
	}
});

test("English PO failures retain the existing bare text and HTTP frame byte-for-byte", () => {
	setLocale("en");
	for (const excerpt of excerpts) {
		const raw = poError("27", excerpt);
		assert.equal(localizeApiError(raw), raw.trim());
		assert.equal(localizeApiError(`400: ${raw}`), `Server error 400: ${raw.trim()}`);
	}
});

test("unowned parse/IO errors, prefixes, invalid lines and multiline diagnostics keep fallback behavior", () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const raw of unrelatedErrors) {
			assert.equal(localizeApiError(raw), raw.trim());
			assert.equal(localizeApiError(`400: ${raw}`),
				`${locale === "es" ? "Error del servidor" : "Server error"} 400: ${raw.trim()}`);
		}
	}
});

let api: typeof import("./api");
let rawFailure = "";
let rejectWithError = false;
let httpFailureStatus = 400;
const windowDescriptor = Object.getOwnPropertyDescriptor(globalThis, "window");
const originalFetch = globalThis.fetch;
const tauriCommands: string[] = [];
before(async () => {
	Object.defineProperty(globalThis, "window", { configurable: true, value: {
		__TAURI_INTERNALS__: { invoke: async (cmd: string) => {
			if (cmd === "get_server_port") return 7842;
			tauriCommands.push(cmd);
			throw rejectWithError ? new Error(rawFailure) : rawFailure;
		} },
	} });
	globalThis.fetch = async () => new Response(rawFailure, { status: httpFailureStatus });
	api = await import("./api");
});
after(() => {
	globalThis.fetch = originalFetch;
	if (windowDescriptor) Object.defineProperty(globalThis, "window", windowDescriptor);
	else Reflect.deleteProperty(globalThis, "window");
	useLogStore.getState().clear();
	setLocale("en");
});

test("YU-RIS encoding refusal through public Tauri inject rejects once without new logs or parameter mutation", async () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const asError of [false, true]) {
			rejectWithError = asError;
			rawFailure = yurisEncodingRefusal;
			const params = { project_path: "synthetic-game", format_id: "yuris", languages: ["es"], mode: "replace" as const, output_dir: "synthetic-output" };
			const beforeParams = structuredClone(params);
			const commandsBefore = tauriCommands.length;
			useLogStore.getState().clear();
			await assert.rejects(api.inject(params), (error: unknown) => {
				assert.ok(error instanceof ApiError);
				assert.equal(error.message, locale === "es" ? yurisEncodingGuidance.es : rawFailure);
				return true;
			});
			assert.deepEqual(tauriCommands.slice(commandsBefore), ["run_inject"]);
			assert.deepEqual(params, beforeParams);
			assert.equal(useLogStore.getState().entries.length, 0, "preserve existing non-PO Tauri logging behavior");
		}
	}
});

test("YU-RIS encoding HTTP guidance preserves raw 500 activity detail and unmatched multiline fallback", async () => {
	// patchPack shares request() with HTTP inject, even when this test process uses Tauri.
	httpFailureStatus = 500;
	try {
		for (const locale of ["en", "es"] as const) {
			setLocale(locale);
			for (const body of [yurisEncodingRefusal, yurisEncodingRefusal + "\nopaque   "]) {
				rawFailure = body;
				useLogStore.getState().clear();
				await assert.rejects(api.patchPack({ game_path: "synthetic-game", output_path: "synthetic.zip" }), {
					message: locale === "es" && body === yurisEncodingRefusal
						? yurisEncodingGuidance.es
						: `${locale === "es" ? "Error del servidor" : "Server error"} 500: ${body.trim()}`,
				});
				const entries = useLogStore.getState().entries;
				assert.equal(entries.length, 1);
				assert.deepEqual([entries[0].level, entries[0].message, entries[0].detail, entries[0].source],
					["error", "API 500: /patch/pack", body, "api"]);
			}
		}
	} finally { httpFailureStatus = 400; }
});

test("real Tauri import localizes the message and logs the original string/Error detail exactly once", async () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const asError of [false, true]) {
			rejectWithError = asError;
			for (const excerpt of excerpts) {
				rawFailure = poError("27", `${excerpt}   `);
				useLogStore.getState().clear();
				await assert.rejects(api.importTranslations("po", "fixture.po"), (error: unknown) => {
					assert.ok(error instanceof ApiError);
					assert.equal(error.message, locale === "es" ? spanishGuidance("27") : rawFailure.trim());
					return true;
				});
				assert.equal(tauriCommands[tauriCommands.length - 1], "import_translations");
				const entries = useLogStore.getState().entries;
				assert.equal(entries.length, 1);
				assert.deepEqual([entries[0].level, entries[0].message, entries[0].detail, entries[0].source],
					["error", locale === "es" ? "Error de Tauri: import_translations" : "Tauri error: import_translations", rawFailure, "api"]);
			}
		}
	}
});

test("real Tauri import does not add logs for unrelated failures", async () => {
	setLocale("es");
	for (const raw of unrelatedErrors) {
		rawFailure = raw;
		useLogStore.getState().clear();
		await assert.rejects(api.importTranslations("po", "fixture.po"), ApiError);
		assert.equal(useLogStore.getState().entries.length, 0);
	}
});

test("real HTTP PO import retains its raw body log without duplicate localization logging", async () => {
	setLocale("es");
	for (const excerpt of excerpts) {
		rawFailure = poError("27", excerpt);
		useLogStore.getState().clear();
		await assert.rejects(api.importPo("fixture content"), { message: spanishGuidance("27") });
		const entries = useLogStore.getState().entries;
		assert.equal(entries.length, 1);
		assert.equal(entries[0].detail, rawFailure);
		assert.equal(entries[0].message, "API 400: /import/po");
	}
});

test("Tauri string/Error rejections use recovery guidance without changing existing logging", async () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const asError of [false, true]) {
			rejectWithError = asError;
			for (const recovery of recoveryErrors) {
				rawFailure = `${recovery.body}   `;
				useLogStore.getState().clear();
				await assert.rejects(api.importTranslations("po", "fixture.po"), (error: unknown) => {
					assert.ok(error instanceof ApiError);
					assert.equal(error.message, recovery[locale]);
					return true;
				});
				assert.equal(useLogStore.getState().entries.length, 0);
			}
		}
	}
});

test("HTTP recovery failures localize guidance and preserve the complete raw activity-log detail", async () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const recovery of recoveryErrors) {
			rawFailure = `${recovery.body}   `;
			useLogStore.getState().clear();
			await assert.rejects(api.patchPack({ game_path: "fixture", output_path: "fixture.zip" }), (error: unknown) => {
				assert.ok(error instanceof ApiError);
				assert.equal(error.message, recovery[locale]);
				return true;
			});
			const entries = useLogStore.getState().entries;
			assert.equal(entries.length, 1);
			assert.deepEqual([entries[0].level, entries[0].message, entries[0].detail, entries[0].source],
				["error", "API 400: /patch/pack", rawFailure, "api"]);
		}
	}
});

test("Tauri second-batch string/Error rejections keep existing logging behavior", async () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const asError of [false, true]) {
			rejectWithError = asError;
			for (const recovery of secondBatchErrors) {
				rawFailure = recovery.body;
				useLogStore.getState().clear();
				await assert.rejects(api.importTranslations("po", "fixture.po"), (error: unknown) => {
					assert.ok(error instanceof ApiError);
					assert.equal(error.message, recovery[locale]);
					return true;
				});
				assert.equal(useLogStore.getState().entries.length, 0);
			}
		}
	}
});

test("HTTP second-batch guidance preserves raw diagnostic activity-log details without duplicate logs", async () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const recovery of secondBatchErrors) {
			rawFailure = recovery.body;
			useLogStore.getState().clear();
			await assert.rejects(api.patchPack({ game_path: "fixture", output_path: "fixture.zip" }), (error: unknown) => {
				assert.ok(error instanceof ApiError);
				assert.equal(error.message, recovery[locale]);
				return true;
			});
			const entries = useLogStore.getState().entries;
			assert.equal(entries.length, 1);
			assert.deepEqual([entries[0].level, entries[0].message, entries[0].detail, entries[0].source],
				["error", "API 400: /patch/pack", rawFailure, "api"]);
		}
		// Opaque long/multiline bodies must still reach the log verbatim, even when unmatched.
		for (const raw of [
			`patch verification failed: ${"opaque; ".repeat(200)}`,
			`patch verification failed: first\nsecond\r\n  `,
		]) {
			rawFailure = raw;
			useLogStore.getState().clear();
			await assert.rejects(api.patchPack({ game_path: "fixture", output_path: "fixture.zip" }), ApiError);
			assert.equal(useLogStore.getState().entries.length, 1);
			assert.equal(useLogStore.getState().entries[0].detail, raw);
		}
	}
});

test("HTTP batch 3 guidance preserves raw activity-log detail and English fallback", async () => {
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const mapping of batch3Errors) {
			rawFailure = mapping.body;
			useLogStore.getState().clear();
			await assert.rejects(api.patchPack({ game_path: "fixture", output_path: "fixture.zip" }), {
				message: locale === "es" ? mapping.es : `Server error 400: ${mapping.body}`,
			});
			const entries = useLogStore.getState().entries;
			assert.equal(entries.length, 1);
			assert.deepEqual([entries[0].level, entries[0].message, entries[0].detail, entries[0].source],
				["error", "API 400: /patch/pack", mapping.body, "api"]);
		}
	}
});

test("an installed patch, denied access and a file in use say what to do", () => {
	const other = "patch verification failed: (patch_id): expected first-patch, found second-patch";
	for (const [locale, installed, denied, inUse] of [
		["en", /^Another patch is installed \(first-patch\)\. Roll it back/, /denied access.*Program Files/, /Another program is using/],
		["es", /^Hay otro parche instalado \(first-patch\)\. Reviértalo/, /negó el acceso.*Program Files/, /Otro programa está usando/],
	] as const) {
		setLocale(locale);
		assert.match(localizeApiError(other), installed);
		// The system writes these in its own language.
		for (const text of ["Access is denied.", "Acceso denegado.", "アクセスが拒否されました。"]) {
			assert.match(localizeApiError(`500: IO error: ${text} (os error 5)`), denied);
		}
		assert.match(localizeApiError("IO error: Permission denied (os error 13)"), denied);
		assert.match(localizeApiError("IO error: The file is in use. (os error 32)"), inUse);
		for (const body of ["IO error: Broken pipe (os error 32)", "IO error: The data is invalid. (os error 13)"]) {
			assert.equal(localizeApiError(body), body);
		}
	}
	setLocale("en");
});

test("batch 3 leaves unstable sentences and unowned diagnostics unchanged", () => {
	const bodies = [
		"game busy: another patch operation is using C:\\private; wait for it to finish and retry",
		"patch error: game busy: another patch operation is using C:\\private; wait for it to finish and retry",
		"incomplete pivot: entry 'private-id' has a missing or blank translation",
		"stale translation for entry 'private-id': source changed after translation; translate again or explicitly mark Reviewed/Approved after checking the current source",
		"backup error: backup private-id source no longer exists or has wrong type (C:\\private)",
		"backup private-id is needed to pack the injection recorded for es; inject again or open another project before deleting it",
		"patch error: replacement lacks 3 required character(s): ['a', 'b', 'c']",
		"parse error in C:\\private: invalid language code: private",
		"database error: disk I/O error",
		String.raw`IO error: cannot open C:\private: Access is denied. (os error 5)`,
	];
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		for (const body of bodies) {
			assert.equal(localizeApiError(body), body);
			assert.equal(localizeApiError(`400: ${body}`),
				`${locale === "es" ? "Error del servidor" : "Server error"} 400: ${body}`);
			assert.equal(new ApiError(body).key, undefined);
		}
	}
});

test("detection failure recognition is unchanged in both locales", async () => {
	const { isDetectionFailure } = await import("./openProjectFlow");
	for (const locale of ["es", "en"] as const) {
		setLocale(locale);
		assert.ok(isDetectionFailure(localizeApiError("format not detected")));
		assert.ok(isDetectionFailure(localizeApiError("422: Could not detect game format")));
		assert.ok(isDetectionFailure(localizeApiError("unsupported format: format not detected")));
		assert.equal(isDetectionFailure(localizeApiError(poError("27", "quote"))), false);
	}
});

test("patch URL policy errors have EN/ES guidance", () => {
    const cases = [
        ["patch URL resolves to a private network address; download refused", "api.error.patchUrlPrivate"],
        ["patch URL redirects to a private network address; download refused", "api.error.patchRedirectPrivate"],
        ["patch URL redirects from https to http; download refused", "api.error.patchUrlDowngrade"],
        ["patch URL exceeded the redirect limit; download refused", "api.error.patchRedirectLimit"],
        ["patch URL has an invalid redirect target; download refused", "api.error.patchRedirectInvalid"],
        ["patch URL host could not be resolved; download refused", "api.error.patchUrlDns"],
    ] as const;
    for (const locale of ["en", "es"] as const) {
        setLocale(locale);
        for (const [message, key] of cases) {
            for (const prefix of ["", "400: "]) {
                const error = new ApiError(prefix + message);
                assert.equal(error.key, key);
                assert.equal(error.message, t(key));
                assert.notEqual(error.message, key);
            }
        }
    }
});

test("unverified backup refusal has an exact localized identity", () => {
  for (const locale of ["en", "es"] as const) {
    setLocale(locale);
    for (const frame of ["", "409: "]) {
      const raw = "backup error: Locust cannot confirm that no project still needs this backup";
      const error = new ApiError(frame + raw);
      assert.equal(error.key, "api.error.backupUnverified");
      assert.equal(error.message, t("api.error.backupUnverified"));
      assert.equal(new ApiError(frame + raw + "\nextra").key, undefined);
    }
  }
});


test("glossary conflict keeps its typed identity and localizes HTTP and Tauri errors in EN/ES", () => {
  const raw = "glossary entry changed or was deleted since editing began; cancel and reopen the entry to review the latest version";
  for (const locale of ["en", "es"] as const) {
    setLocale(locale);
    const expected = locale === "es"
      ? "La entrada del glosario cambió o se eliminó mientras la editaba. Se conserva su borrador. Cancele la edición y vuelva a abrir la entrada para revisar la versión más reciente."
      : "The glossary entry changed or was deleted while you were editing. Your draft is preserved. Cancel and reopen the entry to review the latest version.";
    for (const frame of ["", "409: "]) {
      const error = new ApiError(frame + raw);
      assert.equal(error.key, "api.error.glossaryConflict");
      assert.equal(error.message, expected);
      assert.equal(error.raw, frame + raw);
    }
  }
});

const healthCases = [
  { name: "healthy", payload: { ok: true, message: "healthy" }, en: "The provider is ready.", es: "El proveedor está listo." },
  { name: "missing provider", payload: { ok: false, message: "provider not found" }, en: "The provider is unavailable. Review its configuration in Settings → Providers.", es: "El proveedor no está disponible. Revise su configuración en Ajustes → Proveedores." },
  { name: "stopped Ollama", payload: { ok: false, message: "provider error: Ollama is not running at http://localhost:11434. Install from https://ollama.ai. Error: connection refused" }, en: "Could not connect to Ollama. Start Ollama and check its address in Settings → Providers, then retry.", es: "No se pudo conectar con Ollama. Inicie Ollama y compruebe su dirección en Ajustes → Proveedores. Después, vuelva a intentarlo." },
  { name: "stopped LM Studio", payload: { ok: false, message: "provider error: LM Studio (local LLM) health check failed: error sending request" }, en: "Could not connect to LM Studio. Start its local server and check its address in Settings → Providers, then retry.", es: "No se pudo conectar con LM Studio. Inicie su servidor local y compruebe su dirección en Ajustes → Proveedores. Después, vuelva a intentarlo." },
  { name: "stopped Argos", payload: { ok: false, message: "provider error: Argos is not running at http://localhost:5000. Locust needs a LibreTranslate server. Error: connection refused" }, en: "Could not connect to Argos. It needs a LibreTranslate server: install it with “pip install libretranslate”, start it with “libretranslate”, check its address in Settings → Providers, then retry.", es: "No se pudo conectar con Argos. Necesita un servidor LibreTranslate: instálelo con «pip install libretranslate», inícielo con «libretranslate» y compruebe su dirección en Ajustes → Proveedores. Después, vuelva a intentarlo." },
  { name: "missing model", payload: { ok: false, message: "provider error: Model 'llama3.2' not found in Ollama. Run: ollama pull llama3.2" }, en: "The selected Ollama model is not installed. Download it in Ollama or select an installed model in Settings → Providers, then retry.", es: "El modelo seleccionado de Ollama no está instalado. Descárguelo en Ollama o seleccione un modelo instalado en Ajustes → Proveedores. Después, vuelva a intentarlo." },
  { name: "timeout key", payload: { ok: false, message: "opaque timeout diagnostic", message_key: "providers.healthCheckTimedOut" }, en: "Provider health check timed out", es: "Se agotó el tiempo de espera de la comprobación del proveedor" },
  { name: "unknown diagnostic and unrecognized key", payload: { ok: false, message: "unrecognized English diagnostic", message_key: "common.save" }, en: "The provider check failed. Review Settings → Providers and the activity details, then retry.", es: "La comprobación del proveedor falló. Revise Ajustes → Proveedores y los detalles de actividad. Después, vuelva a intentarlo." },
];
for (const locale of ["en", "es"] as const) {
  for (const fixture of healthCases) {
    test(`HTTP 200 health ${fixture.name} localizes in ${locale} and logs the original detail`, async () => {
      setLocale(locale);
      rawFailure = JSON.stringify(fixture.payload);
      httpFailureStatus = 200;
      useLogStore.getState().clear();
      try {
        const result = await api.checkProviderHealth("ollama");
        assert.equal(result.ok, fixture.payload.ok);
        assert.equal(result.message, fixture[locale]);
        assert.equal(result.rawMessage, fixture.payload.message);
        const entries = useLogStore.getState().entries;
        assert.equal(entries.length, 1);
        assert.equal(entries[0].level, fixture.payload.ok ? "info" : "warning");
        assert.equal(entries[0].message, fixture[locale]);
        assert.equal(entries[0].detail, fixture.payload.message);
      } finally { httpFailureStatus = 400; }
    });
  }
}

// Exact server/Tauri bodies (routes/io.rs, routes/speakers.rs, font_patch.rs, commands.rs).
const ownedServerErrors = [
	{
		raw: "no entries to export", key: "api.error.nothingToExport",
		en: "Nothing to export: no strings match the selected language and scope.",
		es: "No hay nada que exportar: ninguna cadena coincide con el idioma y el alcance seleccionados.",
	},
	{
		raw: "speaker not found", key: "api.error.speakerNotFound",
		en: "This speaker no longer exists. Refresh the speaker list.",
		es: "Este personaje ya no existe. Actualice la lista de personajes.",
	},
	{
		raw: "The current project has no translated text. Translate entries before generating a font patch.", key: "api.error.fontPatchNoTranslations",
		en: "The current project has no translated text. Translate entries before generating a font patch.",
		es: "El proyecto actual no tiene texto traducido. Traduzca entradas antes de generar un parche de fuentes.",
	},
	{
		raw: "Select a clean game copy or roll back its installed patch before generating a font patch.", key: "api.error.fontPatchPatchedGame",
		en: "Select a clean game copy or roll back its installed patch before generating a font patch.",
		es: "Seleccione una copia limpia del juego o revierta su parche instalado antes de generar un parche de fuentes.",
	},
	{
		raw: "output_path already exists; choose a new file name", key: "api.error.outputPathExists",
		en: "The output file already exists. Choose a new file name.",
		es: "El archivo de salida ya existe. Elija un nombre de archivo nuevo.",
	},
	{
		raw: "game_path must be an existing game directory or file", key: "api.error.gamePathMustExist",
		en: "The game path must be an existing game folder or file.",
		es: "La ruta del juego debe ser una carpeta o un archivo de juego existente.",
	},
] as const;

for (const locale of ["en", "es"] as const) {
	test(`${locale}: owned export, speaker and font-patch refusals map to catalog guidance`, () => {
		setLocale(locale);
		for (const mapping of ownedServerErrors) {
			for (const frame of ["", "400: ", "409: "]) {
				const error = new ApiError(frame + mapping.raw);
				assert.equal(error.key, mapping.key, mapping.raw);
				assert.equal(error.message, mapping[locale]);
				assert.equal(error.raw, frame + mapping.raw);
			}
		}
	});
}

test("an undo that an update of the game stops says what to do in EN and ES", () => {
	const body = "patch verification failed: 2 file(s) changed after the patch was installed, as after an update of the game: data/a.json, www/b.js. Nothing was changed. Force puts back the files from before the patch";
	setLocale("en");
	assert.equal(
		localizeApiError(`409: ${body}`),
		"2 file(s) changed after the patch was installed, as after an update of the game: data/a.json, www/b.js. Nothing was changed. Force puts back the files from before the patch. If the game was updated, let its store check the files afterwards, or install the new version again.",
	);
	setLocale("es");
	assert.equal(
		localizeApiError(body),
		"2 archivo(s) cambiaron después de instalar el parche, como ocurre al actualizar el juego: data/a.json, www/b.js. No se modificó nada. Forzar devuelve los archivos anteriores al parche. Si el juego se actualizó, pida después a su tienda que verifique los archivos o instale de nuevo la versión nueva.",
	);
	setLocale("en");
	assert.notEqual(localizeApiError(`${body}\nmore`), localizeApiError(body));
});

test("a Direct injection into changed files says what to do in EN and ES", () => {
	const body = 'injection error: source_changed: previously injected file "www/data/Map001.json" no longer matches its recorded hash/size; refusing to install new output until that file is restored. If this folder holds a new version of the game, move the whole folder away, put the new version in its place, open or extract it again and inject';
	setLocale("en");
	assert.equal(
		localizeApiError(`409: ${body}`),
		"The file www/data/Map001.json changed after the last injection, so nothing was written. If you updated the game, move its whole folder away, put the new version in its place, open it again and inject. Otherwise restore the backup of that injection first.",
	);
	setLocale("es");
	assert.equal(
		localizeApiError(body),
		"El archivo www/data/Map001.json cambió después de la última inyección, así que no se escribió nada. Si actualizó el juego, mueva toda su carpeta a otro lugar, ponga la versión nueva en su sitio, ábrala de nuevo e inyecte. Si no, restaure antes la copia de seguridad de esa inyección.",
	);
	setLocale("en");
	assert.notEqual(localizeApiError(`${body}\nmore`), localizeApiError(body));
});

test("a game with half a backup restored says what to do in EN and ES", () => {
	const body = 'backup error: the restore of backup 20261225T1200-ab into this game was stopped halfway; restore that backup again. If it no longer exists, put a clean copy of the game in this folder, or delete "C:/game/.locust-unfinished-restore" to go on with the files as they are';
	for (const [locale, start] of [["en", "The restore of backup 20261225T1200-ab into this game was stopped halfway"], ["es", "La restauración de la copia de seguridad 20261225T1200-ab en este juego se detuvo a la mitad"]] as const) {
		setLocale(locale);
		assert.ok(localizeApiError(`500: ${body}`).startsWith(start));
	}
	setLocale("en");
});

test("a patched game says why it is not opened in EN and ES", () => {
	const body = 'IO error: a Locust patch is installed in this game: "game/script.rpy" is the file of the patch, not the original one. Its texts would become the source texts of the project, and the saved translations would go back to pending. Undo the patch first, or choose a clean copy of the game';
	for (const [locale, start] of [["en", "A Locust patch is installed in this game: the file game/script.rpy "], ["es", "Hay un parche de Locust instalado en este juego: el archivo game/script.rpy "]] as const) {
		setLocale(locale);
		assert.ok(localizeApiError(body).startsWith(start));
		assert.ok(localizeApiError(`400: ${body}`).startsWith(start));
	}
	setLocale("en");
});

test("an update that is refused says why in EN and ES", () => {
	const own = 'IO error: the new version already has a Locust project: "C:/games/New.locust.db". Close Locust, move that file to another folder and update again';
	const other = "IO error: this is not a version of the same game: 3 of the 1200 translated texts are in it. Nothing was changed";
	const injected = 'IO error: a file of this folder still has the translation that Locust wrote: "game/script.rpy". Choose a clean copy of the new version. Nothing was changed';
	setLocale("en");
	assert.equal(localizeApiError(injected), "The file game/script.rpy of this folder still has the translation that Locust wrote. Put a clean copy of the new version in another folder and choose that one. Nothing was changed.");
	assert.equal(localizeApiError(`400: ${own}`), "The new version already has a Locust project: C:/games/New.locust.db. Close Locust, move that file to another folder and try again.");
	assert.equal(localizeApiError(other), "The folder does not seem to have a version of the same game: only 3 of the 1200 translated texts are in it. Nothing was changed.");
	setLocale("es");
	assert.equal(localizeApiError(`400: ${injected}`), "El archivo game/script.rpy de esta carpeta aún tiene la traducción que escribió Locust. Ponga una copia limpia de la versión nueva en otra carpeta y elija esa. No se modificó nada.");
	assert.equal(localizeApiError(own), "La versión nueva ya tiene un proyecto de Locust: C:/games/New.locust.db. Cierre Locust, mueva ese archivo a otra carpeta e inténtelo de nuevo.");
	assert.equal(localizeApiError(`400: ${other}`), "La carpeta no parece tener una versión del mismo juego: solo contiene 3 de los 1200 textos traducidos. No se modificó nada.");
	setLocale("en");
	assert.notEqual(localizeApiError(`${other}\nmore`), localizeApiError(other));
});

test("owned refusal near misses keep the unknown-error fallback", () => {
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const body of ["no entries to export for file 'a.rpy'; known files: b.rpy", "speaker not found: Alice", "output_path already exists", "no entries to export\nextra"]) {
			assert.equal(new ApiError(body).key, undefined, body);
			assert.equal(localizeApiError(body), body);
		}
	}
	setLocale("en");
});

test("a project file that cannot be used says why, in both languages", () => {
	const path = String.raw`C:\games\Game.locust.db`;
	const cannotRead = (reason: string) => `400: IO error: cannot read the project "${path}": ${reason}`;
	for (const locale of ["en", "es"] as const) {
		setLocale(locale);
		for (const [body, expected] of [
			["500: database error: database is locked", t("api.error.databaseLocked")],
			["500: database error: database or disk is full", t("api.error.databaseFull")],
			["500: database error: attempt to write a readonly database", t("api.error.databaseReadOnly")],
			["500: database error: database disk image is malformed", t("api.error.databaseDamaged")],
			[cannotRead("database is locked"), t("api.error.databaseLocked")],
			[cannotRead("database disk image is malformed"), t("api.error.databaseDamaged")],
			[cannotRead("unable to open database file"), t("api.error.projectUnreadable", { path, reason: "unable to open database file" })],
		]) assert.equal(localizeApiError(body), expected);
	}
	setLocale("en");
});
