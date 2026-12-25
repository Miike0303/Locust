/**
 * Run: npx --yes tsx src/lib/translationCost.test.ts
 */
import assert from "node:assert/strict";
import {
	editorStatsKey,
	formatUsdCost,
	shouldShowTranslationCost,
	translationCompleteToastKey,
} from "./translationCost.ts";

assert.equal(shouldShowTranslationCost(0), false);
assert.equal(shouldShowTranslationCost(-0.01), false);
assert.equal(shouldShowTranslationCost(Number.NaN), false);
assert.equal(shouldShowTranslationCost(0.0001), true);
assert.equal(shouldShowTranslationCost(1.25), true);

assert.equal(formatUsdCost(0), "0.0000");
assert.equal(formatUsdCost(0.01234), "0.0123");
assert.equal(formatUsdCost(1.2), "1.2000");

assert.equal(translationCompleteToastKey(0), "translate.toast.complete");
assert.equal(
	translationCompleteToastKey(0.05),
	"translate.toast.completeWithCost",
);
// Negative: free runs must not pick the with-cost key (would show $0.0000).
assert.notEqual(
	translationCompleteToastKey(0),
	"translate.toast.completeWithCost",
);

assert.equal(editorStatsKey(0), "editor.stats");
assert.equal(editorStatsKey(2), "editor.statsWithCost");
assert.equal(editorStatsKey(2, true), "editor.statsWithPartialCost");
assert.equal(editorStatsKey(0, true), "editor.stats");

console.log("translationCost.test.ts: ok");

// Missing legacy metadata is unknown; a known subtotal is explicitly partial.
import { formatObservedCost } from "./translationCost";
import type { TranslateFn } from "./i18n";
const costLabels = ((key: string, params?: Record<string, unknown>) =>
    key === "cost.partial" ? `partial:${params?.cost}` : "unknown") as TranslateFn;
assert.equal(formatObservedCost(0, undefined, costLabels), "unknown");
assert.equal(formatObservedCost(0, false, costLabels), "unknown");
assert.equal(formatObservedCost(0.25, false, costLabels), "partial:0.2500");
assert.equal(formatObservedCost(0, true, costLabels), "$0.0000");
