import assert from "node:assert/strict";
import { after, beforeEach, test } from "node:test";
import { registerHooks } from "node:module";
import { readFileSync } from "node:fs";
import { setLocale, t } from "../lib/i18n";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
const h = {
  t, states: [] as any[], cursor: 0, effects: [] as (() => void)[], logs: [] as any[],
  checks: 0, downloads: 0, installs: 0, relaunches: 0,
  check: null as null | (() => Promise<any>), install: null as null | (() => Promise<void>),
  restart: null as null | (() => Promise<void>), event: null as null | ((event: any) => void),
  jobs: null as null | (() => Promise<any>), jobQueries: 0,
  state(initial: any) {
    const i = this.cursor++;
    if (!(i in this.states)) this.states[i] = typeof initial === "function" ? initial() : initial;
    return [this.states[i], (value: any) => { this.states[i] = typeof value === "function" ? value(this.states[i]) : value; }];
  },
  effect(fn: () => void, deps: unknown[]) {
    const i = this.cursor++;
    if (!(i in this.states)) { this.states[i] = deps; this.effects.push(fn); }
  },
};
(globalThis as any).__updater = h;
const hooks = registerHooks({
  resolve(specifier, context, nextResolve) {
    if (context.parentURL?.endsWith("/components/UpdateChecker.tsx")) {
      const stubs: Record<string, string> = {
        react: "export const useState=initial=>h.state(initial);export const useRef=initial=>h.state(()=>({current:initial}))[0];export const useEffect=(fn,deps)=>h.effect(fn,deps);",
        "../lib/runtime": "export const IS_TAURI=true;",
        "../lib/i18n": "export const t=h.t;export const useT=()=>h.t;",
        "../stores/logStore": "export const addLog=(...args)=>h.logs.push(args);",
        "../lib/api": "export const getActiveJobs=async()=>{h.jobQueries++;return h.jobs?h.jobs():{translation:null,patches:[]};};",
        "@tauri-apps/plugin-updater": "export const check=async()=>{h.checks++;return h.check?h.check():{version:'9.0.0',body:'Release notes',download:async event=>{h.downloads++;h.event=event;await h.install?.();},install:async()=>{h.installs++;}};};",
        "@tauri-apps/plugin-process": "export const relaunch=async()=>{h.relaunches++;await h.restart?.();};",
      };
      if (stubs[specifier]) return { shortCircuit: true, url: `data:text/javascript,${encodeURIComponent("const h=globalThis.__updater;" + stubs[specifier])}` };
    }
    return nextResolve(specifier, context);
  },
});
const { default: UpdateChecker, triggerUpdateCheck, requestUpdateCheck } = await import("./UpdateChecker");
after(() => { hooks.deregister(); Reflect.deleteProperty(globalThis, "__updater"); setLocale("en"); });
beforeEach(() => {
  h.states = []; h.cursor = 0; h.effects = []; h.logs = [];
  h.checks = 0; h.downloads = 0; h.installs = 0; h.relaunches = 0;
  h.check = null; h.install = null; h.restart = null; h.event = null;
  h.jobs = null; h.jobQueries = 0;
  setLocale("en");
});
function render(): any {
  h.cursor = 0;
  const tree = UpdateChecker();
  const effects = h.effects; h.effects = [];
  effects.forEach(effect => effect());
  return tree;
}
function nodes(tree: any): any[] {
  if (tree == null || typeof tree !== "object") return [];
  if (Array.isArray(tree)) return tree.flatMap(nodes);
  return [tree, ...nodes(tree.props?.children)];
}
function text(tree: any): string {
  if (tree == null || typeof tree === "boolean") return "";
  if (typeof tree === "string" || typeof tree === "number") return String(tree);
  if (Array.isArray(tree)) return tree.map(text).join("");
  return text(tree.props?.children);
}
function button(tree: any, label: string) {
  const node = nodes(tree).find(node => node.type === "button" && text(node) === label);
  assert.ok(node, `button exists: ${label}`);
  return node;
}
async function flush() {
  for (let i = 0; i < 4; i++) await new Promise(resolve => setImmediate(resolve));
}
async function available() { render(); await flush(); return render(); }

test("repeated clicks synchronously claim one operation before the second check resolves", async () => {
  const tree = await available();
  const pending = deferred<any>();
  h.check = () => pending.promise;
  const click = button(tree, t("update.download")).props.onClick;
  const operations = [click(), click(), click()];
  await flush();
  const checks = h.checks;
  const busyText = text(render());
  pending.resolve({ download: async () => { h.downloads++; }, install: async () => { h.installs++; } });
  await Promise.all(operations);
  assert.equal(checks, 2, "one mount check and one download check");
  assert.ok(busyText.includes(t("update.downloading")));
  assert.equal(h.downloads, 1);
  assert.equal(h.relaunches, 1);
});

test("download Finished means installing; only a resolved installation means installed", async () => {
  const pending = deferred<void>();
  const restarting = deferred<void>();
  h.install = () => pending.promise;
  h.restart = () => restarting.promise;
  const operation = button(await available(), t("update.download")).props.onClick();
  await flush();
  h.event!({ event: "Started", data: { contentLength: 10 } });
  h.event!({ event: "Progress", data: { chunkLength: 10 } });
  assert.ok(!text(render()).includes(t("update.installed")));
  h.event!({ event: "Finished" });
  const duringInstall = text(render());
  pending.resolve();
  await flush();
  const afterInstall = text(render());
  restarting.resolve();
  await operation;
  assert.ok(!duringInstall.includes(t("update.installed")));
  assert.ok(duringInstall.includes(t("update.installing" as any)));
  assert.ok(afterInstall.includes(t("update.installed")));
});

test("an install rejection after Finished never relaunches", async () => {
  const pending = deferred<void>(); h.install = () => pending.promise;
  const operation = button(await available(), t("update.download")).props.onClick();
  await flush(); h.event!({ event: "Finished" });
  pending.reject(new Error("installer permission denied"));
  await operation;
  assert.equal(h.relaunches, 0);
  assert.ok(!text(render()).includes(t("update.installed")));
  assert.equal(h.logs[0]?.[2], "installer permission denied");
});

for (const locale of ["en", "es"] as const) {
  for (const phase of ["check", "install"] as const) {
    test(`${phase} failures use ${locale} guidance, log diagnostics and allow retry`, async () => {
      setLocale(locale);
      const tree = await available();
      const raw = `${phase} opaque plugin failure`;
      if (phase === "check") h.check = async () => { throw new Error(raw); };
      else h.install = async () => { throw new Error(raw); };
      await button(tree, t("update.download")).props.onClick();
      const failed = render();
      const guidance = locale === "es"
        ? "No se pudo instalar la actualización. Revise los detalles de actividad y vuelva a intentarlo."
        : "Could not install the update. Review the activity details and retry.";
      assert.ok(text(failed).includes(guidance));
      assert.ok(!text(failed).includes(raw));
      assert.equal(h.logs[0]?.[2], raw);
      assert.equal(h.relaunches, 0);
      h.check = null; h.install = null;
      await button(failed, t("common.retry")).props.onClick();
      assert.equal(h.relaunches, 1);
    });
  }
  test(`manual update check failures localize in ${locale} and log details`, async () => {
    setLocale(locale);
    const raw = "raw update service failure";
    h.check = async () => { throw new Error(raw); };
    const result = await triggerUpdateCheck();
    assert.equal(result.kind, "error");
    assert.ok(!JSON.stringify(result).includes(raw));
    assert.equal(h.logs[0]?.[2], raw);
  });
}

for (const locale of ["en", "es"] as const) {
  test(`${locale}: the icon-only dismiss button on an error has an accessible name and still dismisses`, async () => {
    setLocale(locale);
    h.install = async () => { throw new Error("install failed"); };
    await button(await available(), t("update.download")).props.onClick();
    const dismiss = nodes(render()).find(node => node.type === "button" && node.props["aria-label"] === t("common.dismiss"));
    assert.ok(dismiss, "error notice exposes a named dismiss button");
    dismiss.props.onClick();
    assert.equal(render(), null);
  });
}

test("silent check failures stay in the activity log and a later check can succeed", async () => {
  h.check = async () => { throw new Error("offline"); };
  render(); await flush();
  assert.equal(render(), null);
  assert.equal(h.logs[0]?.[2], "offline");
  h.check = null;
  assert.equal((await triggerUpdateCheck()).kind, "available");
});

test("an update disappearing during recheck releases ownership and reports up to date", async () => {
  const tree = await available();
  h.check = async () => null;
  await button(tree, t("update.download")).props.onClick();
  assert.ok(text(render()).includes(t("update.upToDate")));
  assert.equal(h.downloads, 0);
  assert.equal(h.relaunches, 0);
});

test("a restart failure retries only relaunch, without reinstalling", async () => {
  h.restart = async () => { throw new Error("restart blocked"); };
  await button(await available(), t("update.download")).props.onClick();
  assert.equal(h.logs[0]?.[2], "restart blocked");
  h.restart = null;
  await button(render(), t("update.restart" as any)).props.onClick();
  assert.equal(h.downloads, 1);
  assert.equal(h.relaunches, 2);
});

for (const locale of ["en", "es"] as const) {
  test(`${locale}: a manual check after Later shows the update again`, async () => {
    setLocale(locale);
    button(await available(), t("common.later")).props.onClick();
    assert.equal(render(), null, "Later hides the automatic prompt");
    const checks = h.checks;
    await requestUpdateCheck();
    assert.equal(h.checks, checks + 1);
    assert.ok(text(render()).includes(t("update.available", { version: "9.0.0" })));
  });

  test(`${locale}: a manual check reports up to date and can be dismissed`, async () => {
    setLocale(locale);
    h.check = async () => null;
    render(); await flush();
    assert.equal(render(), null, "the silent startup check shows nothing when current");
    const pending = requestUpdateCheck();
    assert.ok(text(render()).includes(t("update.checking")), "the manual check is visible while it runs");
    await pending;
    const tree = render();
    assert.ok(text(tree).includes(t("update.upToDate")));
    const dismiss = nodes(tree).find(node => node.type === "button" && node.props["aria-label"] === t("common.dismiss"));
    assert.ok(dismiss, "the up-to-date notice can be dismissed");
    dismiss.props.onClick();
    assert.equal(render(), null);
  });

  test(`${locale}: a failed manual check is shown to the user with a retry, not only logged`, async () => {
    setLocale(locale);
    h.check = async () => { throw new Error("offline"); };
    render(); await flush();
    assert.equal(render(), null, "the silent startup failure stays in the log");
    assert.equal(h.logs.length, 1);
    await requestUpdateCheck();
    const failed = render();
    assert.ok(text(failed).includes(t("update.checkFailed")));
    assert.ok(text(failed).includes(t("update.checkFailedHint")));
    assert.ok(!text(failed).includes("offline"));
    assert.equal(h.logs[1]?.[2], "offline");
    h.check = async () => null;
    await button(failed, t("common.retry")).props.onClick();
    assert.ok(text(render()).includes(t("update.upToDate")));
  });
}

test("every update notice control uses the accent focus ring", async () => {
  const assertRings = (tree: any) => {
    const controls = nodes(tree).filter(node => node.type === "button");
    assert.ok(controls.length > 0);
    for (const control of controls) assert.match(String(control.props.className), /focus(-visible)?:ring-accent-fg/, text(control) || control.props["aria-label"]);
  };
  assertRings(await available());
  h.check = async () => { throw new Error("offline"); };
  await requestUpdateCheck();
  assertRings(render());
  h.check = async () => null;
  await requestUpdateCheck();
  assertRings(render());
});

for (const locale of ["en", "es"] as const) {
  test(`${locale}: a running translation holds the install until it ends, then retry installs`, async () => {
    setLocale(locale);
    const tree = await available();
    h.jobs = async () => ({ translation: "job-1", patches: [] });
    await button(tree, t("update.download")).props.onClick();
    const held = render();
    const guidance = locale === "es"
      ? "Locust está traduciendo, inyectando, restaurando o aplicando un parche. Espere a que termine, o cancélelo si es posible, y luego instale la actualización."
      : "Locust is translating, injecting, restoring or patching. Wait until it finishes, or cancel it if you can, then install the update.";
    assert.ok(text(held).includes(guidance));
    assert.ok(text(held).includes(t("update.waiting" as any)));
    assert.equal(h.checks, 1, "only the mount check ran; nothing was downloaded");
    assert.equal(h.downloads, 0);
    assert.equal(h.relaunches, 0);
    h.jobs = null;
    await button(held, t("common.retry")).props.onClick();
    assert.equal(h.downloads, 1);
    assert.equal(h.relaunches, 1);
  });
}

test("a running patch job holds a restart retry without reinstalling", async () => {
  h.restart = async () => { throw new Error("restart blocked"); };
  await button(await available(), t("update.download")).props.onClick();
  h.restart = null;
  h.jobs = async () => ({ translation: null, patches: ["patch-1"] });
  await button(render(), t("update.restart" as any)).props.onClick();
  assert.ok(text(render()).includes(t("update.jobRunning" as any)));
  assert.equal(h.relaunches, 1, "the held retry did not relaunch");
  h.jobs = null;
  await button(render(), t("update.restart" as any)).props.onClick();
  assert.equal(h.downloads, 1);
  assert.equal(h.relaunches, 2);
});

test("an injection or a restore holds the install", async () => {
  h.jobs = async () => ({ translation: null, patches: [], project: true });
  await button(await available(), t("update.download")).props.onClick();
  assert.ok(text(render()).includes(t("update.jobRunning" as any)));
  assert.equal(h.downloads, 0);
  assert.equal(h.relaunches, 0);
});

test("a job that starts during the download holds the install and nothing is installed", async () => {
  let queries = 0;
  h.jobs = async () => (++queries === 1
    ? { translation: null, patches: [] }
    : { translation: "started-during-download", patches: [] });
  await button(await available(), t("update.download")).props.onClick();
  assert.equal(h.downloads, 1);
  assert.equal(h.installs, 0, "the downloaded update was not installed");
  assert.equal(h.relaunches, 0);
  const held = render();
  assert.ok(text(held).includes(t("update.jobRunning" as any)));
  h.jobs = null;
  await button(held, t("common.retry")).props.onClick();
  assert.equal(h.downloads, 1, "the finished download is used");
  assert.equal(h.installs, 1);
  assert.equal(h.relaunches, 1);
});

test("an install that failed is tried again without another download", async () => {
  let fail = true;
  h.check = async () => ({
    version: "9.0.0", body: "", download: async () => { h.downloads++; },
    install: async () => { h.installs++; if (fail) throw new Error("installer refused"); },
  });
  await button(await available(), t("update.download")).props.onClick();
  fail = false;
  await button(render(), t("common.retry")).props.onClick();
  assert.equal(h.downloads, 1);
  assert.equal(h.installs, 2);
  assert.equal(h.relaunches, 1);
});

test("the version in the panel is the one that is installed", async () => {
  const installed: string[] = [];
  const version = (name: string, works: boolean) => async () => ({
    version: name, body: "", download: async () => { h.downloads++; },
    install: async () => { if (!works) throw new Error("installer refused"); installed.push(name); },
  });
  h.check = version("9.0.0", false);
  await button(await available(), t("update.download")).props.onClick();
  h.check = version("10.0.0", true);
  await requestUpdateCheck();
  const tree = render();
  assert.ok(text(tree).includes(t("update.available", { version: "10.0.0" })));
  await button(tree, t("update.download")).props.onClick();
  assert.deepEqual(installed, ["10.0.0"]);
  // It was used: another round downloads again.
  await requestUpdateCheck();
  await button(render(), t("update.download")).props.onClick();
  assert.equal(h.downloads, 3);
});

test("a manual check while the startup check runs shows that check", async () => {
  const pending = deferred<any>();
  h.check = () => pending.promise;
  render(); await flush();
  assert.equal(render(), null);
  const manual = requestUpdateCheck();
  assert.ok(text(render()).includes(t("update.checking")));
  pending.resolve(null);
  await manual;
  assert.equal(h.checks, 1, "the running check is used");
  assert.ok(text(render()).includes(t("update.upToDate")));
});

test("the startup check that a user asked about reports its failure", async () => {
  const pending = deferred<any>();
  h.check = () => pending.promise;
  render(); await flush();
  const manual = requestUpdateCheck();
  pending.reject(new Error("offline"));
  await manual;
  assert.ok(text(render()).includes(t("update.checkFailedHint")));
});

test("the panel says that Locust closes to install, before the user starts it", async () => {
  // On Windows Locust ends as soon as the installer starts: later is too late.
  assert.match(text(await available()), /Locust closes to install/);
});

test("the panel clears the bottom bar and the messages", async () => {
  const classes = String((await available()).props.className).split(" ");
  assert.ok(classes.includes("bottom-12"));
  assert.ok(classes.includes("left-4"));
  const messages = readFileSync(new URL("./ToastContainer.tsx", import.meta.url), "utf8");
  assert.match(messages, /"fixed bottom-12 right-4 /, "messages are on the right");
});

test("an unreachable backend does not block installing the update", async () => {
  h.jobs = async () => { throw new Error("backend down"); };
  await button(await available(), t("update.download")).props.onClick();
  assert.ok(h.jobQueries >= 1);
  assert.equal(h.downloads, 1);
  assert.equal(h.relaunches, 1);
});
