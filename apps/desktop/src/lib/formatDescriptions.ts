import { en } from "./i18n/en";
import type { MessageKey } from "./i18n";

/** The backend `description` is developer documentation (codecs, XOR keys, test
 * notes). It is only the fallback for a format without a text in the catalogs. */
export function formatDescriptionKey(formatId: string): MessageKey | null {
  const key = `format.desc.${formatId}`;
  return key in en ? (key as MessageKey) : null;
}
