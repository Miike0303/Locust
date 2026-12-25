/** F5, Ctrl+R and Ctrl+Shift+R (Cmd on a Mac). */
function isReloadKey(e: KeyboardEvent): boolean {
  if (e.key === "F5") return true;
  return (e.ctrlKey || e.metaKey) && !e.altKey && (e.key.toLowerCase() === "r" || (e.code === "KeyR" && !/^[a-z]$/i.test(e.key)));
}

/** In a desktop window these keys are only pressed by mistake, and loading the
 * page again loses the progress of a running patch or injection. The listener
 * goes away with the app, so they still help when the whole page has crashed. */
export function blockReloadKeys(target: Window = window): () => void {
  const handler = (e: KeyboardEvent) => {
    if (isReloadKey(e)) e.preventDefault();
  };
  target.addEventListener("keydown", handler, true);
  return () => target.removeEventListener("keydown", handler, true);
}
