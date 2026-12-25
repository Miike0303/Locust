import assert from "node:assert/strict";
import { test } from "node:test";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { setLocale, t } from "../lib/i18n/index.ts";
import Settings from "./Settings.tsx";

test("long section names wrap in the side menu and stay on one line in the narrow row", () => {
  setLocale("es");
  try {
    const page = createElement(MemoryRouter, { initialEntries: ["/settings?section=defaults"] }, createElement(Settings));
    const html = renderToStaticMarkup(createElement(QueryClientProvider, { client: new QueryClient() }, page));
    const button = html.match(new RegExp(`<button[^>]*class="([^"]*)"[^>]*>${t("settings.nav.defaults")}</button>`));
    assert.ok(button, "the section is in the menu");
    const classes = button[1].split(" ");
    assert.ok(classes.includes("whitespace-nowrap"));
    assert.ok(classes.includes("min-[1200px]:whitespace-normal"));
  } finally {
    setLocale("en");
  }
});
