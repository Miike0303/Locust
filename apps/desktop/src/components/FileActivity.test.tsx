import assert from "node:assert/strict";
import { test } from "node:test";
import { setLocale, t } from "../lib/i18n";
import { fileActivityText } from "./FileActivity";

test("a long file operation names its step and how far it is", () => {
	const activity = { step: "backup", done: 45, total: 100 };
	setLocale("en");
	assert.equal(fileActivityText(activity, t), "Making the backup… 45%");
	setLocale("es");
	assert.equal(fileActivityText(activity, t), "Haciendo la copia de seguridad… 45%");
	assert.equal(fileActivityText({ step: "write", done: 0, total: 0 }, t), "Escribiendo la traducción…");
	// The total is an estimate.
	assert.equal(fileActivityText({ step: "check", done: 100, total: 100 }, t), "Comprobando los archivos…");
	assert.equal(fileActivityText({ step: "a new step", done: 1, total: 2 }, t), null);
	assert.equal(fileActivityText(null, t), null);
	assert.equal(fileActivityText(undefined, t), null);
	setLocale("en");
});
