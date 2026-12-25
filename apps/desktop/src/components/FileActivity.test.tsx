import assert from "node:assert/strict";
import { test } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { setLocale, t } from "../lib/i18n";
import { CancelInjection, fileActivityText } from "./FileActivity";

test("a long file operation names its step and how far it is", () => {
	const still = { can_cancel: false, cancelling: false };
	const activity = { ...still, step: "backup", done: 45, total: 100 };
	setLocale("en");
	assert.equal(fileActivityText(activity, t), "Making the backup… 45%");
	setLocale("es");
	assert.equal(fileActivityText(activity, t), "Haciendo la copia de seguridad… 45%");
	assert.equal(fileActivityText({ ...still, step: "write", done: 0, total: 0 }, t), "Escribiendo la traducción…");
	// The total is an estimate.
	assert.equal(fileActivityText({ ...still, step: "check", done: 100, total: 100 }, t), "Comprobando los archivos…");
	assert.equal(fileActivityText({ ...still, step: "a new step", done: 1, total: 2 }, t), null);
	assert.equal(fileActivityText(null, t), null);
	assert.equal(fileActivityText(undefined, t), null);
	setLocale("en");
});

test("a running injection offers to cancel it until it changes the game", () => {
	const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
	const shown = (activity: object | null) => {
		client.setQueryData(["file-activity"], activity);
		return renderToStaticMarkup(createElement(QueryClientProvider, { client }, createElement(CancelInjection)));
	};
	const activity = { step: "copy", done: 1, total: 2, can_cancel: true, cancelling: false };
	try {
		assert.ok(shown(activity).includes(t("inject.cancel")));
		assert.equal(shown({ ...activity, can_cancel: false }), "");
		assert.equal(shown(null), "");
		assert.equal(fileActivityText({ ...activity, can_cancel: false, cancelling: true }, t), t("fileActivity.cancelling"));
	} finally { client.clear(); }
});
