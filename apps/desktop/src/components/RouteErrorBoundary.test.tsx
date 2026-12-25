import assert from "node:assert/strict";
import { afterEach, test } from "node:test";
import RouteErrorBoundary from "./RouteErrorBoundary";
import { setLocale, t } from "../lib/i18n";
import { useLogStore } from "../stores/logStore";

afterEach(() => setLocale("en"));

for (const locale of ["en", "es"] as const) {
	test(`${locale}: a crashed page is reported in the activity log`, (ctx) => {
		setLocale(locale);
		const written = ctx.mock.method(console, "error", () => {});
		const before = useLogStore.getState().entries.length;
		const boundary = new RouteErrorBoundary({});
		const error = new Error("cannot read rows");
		error.stack = "render@app.js"; // WebKit writes no message here.
		boundary.componentDidCatch(error, { componentStack: "\n    at Editor" });
		const logs = useLogStore.getState().entries;
		assert.equal(logs.length, before + 1);
		const entry = logs.find(log => log.detail?.includes("cannot read rows"));
		assert.ok(entry);
		assert.equal(entry.level, "error");
		assert.equal(entry.message, t("route.crash.title"));
		assert.match(entry.detail ?? "", /^Error: cannot read rows\nrender@app\.js/);
		assert.match(entry.detail ?? "", /at Editor/);
		assert.equal(written.mock.callCount(), 1);
	});
}
