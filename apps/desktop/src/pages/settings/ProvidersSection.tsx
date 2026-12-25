import { useQuery } from "@tanstack/react-query";
import clsx from "clsx";
import { CheckCircle, Loader, XCircle } from "lucide-react";
import { useState } from "react";
import { SETTINGS_INPUT_CLASS } from "../../components/BufferedSetting";
import { checkProviderHealth, getConfig, getProviders } from "../../lib/api";
import { useT } from "../../lib/i18n";
import { resolveProviderReadiness } from "../../lib/providerReadiness";
import { GROK_SUB_PROVIDER_ID } from "../../lib/xaiAuth";
import GrokSubCard from "./GrokSubCard";
import ModelPolicySettings from "./ModelPolicySettings";
import SectionState from "./SectionState";
import useSettingsSave from "./useSettingsSave";

// Suggestions, not a limit: any model id can be typed. The first one is the
// model the backend uses when none is saved (openai.rs, claude.rs, ollama.rs, lib.rs).
const MODELS: Record<string, string[]> = {
  openai: ["gpt-4o-mini", "gpt-6-luna", "gpt-6.1-terra", "gpt-6.2-sol"],
  claude: ["claude-haiku-4-5-20251001", "claude-haiku-5-5", "claude-sonnet-5-5", "claude-opus-5-5"],
  deepseek: ["deepseek-v4-flash"],
  grok: ["grok-4.6"],
  gemini: ["gemini-2.5-flash"],
  lmstudio: ["qwen/qwen3-14b"],
  ollama: ["llama3.2"],
};

// The servers that run on this computer or on another one of the user.
const ADDRESSES: Record<string, string> = {
  argos: "http://localhost:5000",
  ollama: "http://localhost:11434",
  lmstudio: "http://localhost:1234",
};

export default function ProvidersSection() {
  const t = useT();
  const providersQuery = useQuery({ queryKey: ["providers"], queryFn: getProviders });
  const configQuery = useQuery({ queryKey: ["config"], queryFn: getConfig });
  const { data: providers } = providersQuery;
  const { data: config } = configQuery;
  const saveSettings = useSettingsSave();
  const [testing, setTesting] = useState<Record<string, boolean>>({});
  const [results, setResults] = useState<Record<string, { ok: boolean; message: string }>>({});
  // Leaving a field with a click on "Test connection" saves it first.
  const [saving] = useState<{ last: Promise<unknown> | null; changes: Record<string, number> }>(() => ({ last: null, changes: {} }));

  const queries = [configQuery, providersQuery];
  const failed = queries.find(query => query.isError);
  if (failed) return <SectionState title={t("settings.providers.title")} state="error" error={failed.error} onRetry={() => {
    for (const query of queries) if (query.isError) void query.refetch();
  }} />;
  if (queries.some(query => query.isPending) || !config || !providers) return <SectionState title={t("settings.providers.title")} state="loading" />;
  if (providers.length === 0) return <SectionState title={t("settings.providers.title")} state="empty" message={t("settings.providers.empty")} />;

  const handleTest = async (id: string) => {
    if (testing[id]) return;
    setTesting((p) => ({ ...p, [id]: true }));
    let tested = saving.changes[id];
    let result: { ok: boolean; message: string };
    try {
      if (saving.last) await saving.last;
      tested = saving.changes[id];
      result = await checkProviderHealth(id);
    } catch (e: any) {
      result = { ok: false, message: e.message };
    }
    // Not if the settings changed meanwhile: these are not the ones that were tested.
    if (saving.changes[id] === tested) setResults((p) => ({ ...p, [id]: result }));
    setTesting((p) => ({ ...p, [id]: false }));
  };

  const saveKey = async (providerId: string, key: string, value: string | null) => {
    setResults(({ [providerId]: _old, ...others }) => others);
    saving.changes[providerId] = (saving.changes[providerId] ?? 0) + 1;
    const save = saveSettings({ providers: { [providerId]: { [key]: value } } });
    saving.last = save;
    const saved = await save;
    if (saving.last === save) saving.last = null;
    return saved;
  };

  // A saved key comes back redacted, so its field starts empty. Leaving the
  // field empty must keep that key; only typed text replaces it, and removing
  // it is an explicit action (an empty api_key clears it in the backend).
  const saveTypedApiKey = async (providerId: string, target: { value: string }) => {
    const value = target.value.trim();
    if (!value) return;
    if (await saveKey(providerId, "api_key", value)) target.value = "";
  };

  const grokSub = providers?.find((p) => p.id === GROK_SUB_PROVIDER_ID);

  return (
    <div className="space-y-6">
      <h2 className="text-page font-bold">{t("settings.providers.title")}</h2>
      {grokSub && config?.default_provider === GROK_SUB_PROVIDER_ID && (
        <p className="text-body text-text-muted">{t("settings.providers.default")}: {grokSub.name}</p>
      )}
      <GrokSubCard provider={grokSub} model={config?.providers?.[GROK_SUB_PROVIDER_ID]?.model} onModelChange={(model) => void saveKey(GROK_SUB_PROVIDER_ID, "model", model)} onTest={() => handleTest(GROK_SUB_PROVIDER_ID)} testing={!!testing[GROK_SUB_PROVIDER_ID]} testResult={results[GROK_SUB_PROVIDER_ID]} />
      {providers?.filter((p) => p.id !== GROK_SUB_PROVIDER_ID).map((p) => {
        const readiness = resolveProviderReadiness(p.id, providers, config);
        const savedKey = !!config?.providers?.[p.id]?.api_key;
        const fieldId = (field: string) => `provider-${p.id}-${field}`;
        return (
        <div key={p.id} className="border border-border bg-surface rounded-xl p-5">
          <div className="flex flex-wrap items-center gap-2 mb-3">
            <h3 className="text-section font-semibold break-words">{p.name}</h3>
            {config?.default_provider === p.id && (
              <span className="px-2 py-0.5 rounded-full border border-border text-caption text-text">
                {t("settings.providers.default")}
              </span>
            )}
            <span className={clsx("px-2 py-0.5 rounded-full text-caption", p.is_free ? "bg-success-muted text-success" : "bg-warning-muted text-warning")}>
              {p.is_free ? t("settings.providers.free") : t("settings.providers.paid")}
            </span>
            {p.requires_api_key && (
              <span className={clsx(
                "px-2 py-0.5 rounded-full text-caption font-medium",
                readiness.ready
                  ? "bg-success-muted text-success"
                  : "bg-warning-muted text-warning"
              )}>
                {readiness.ready ? t("settings.providers.configured") : t("settings.providers.needsApiKey")}
              </span>
            )}
          </div>

          {p.requires_api_key && (
            <div className="mb-3">
              <label htmlFor={fieldId("api-key")} className="text-body text-text-muted">{t("settings.providers.apiKey")}</label>
              <div className="mt-1 flex flex-wrap items-center gap-2">
                <input
                  id={fieldId("api-key")}
                  type="password"
                  autoComplete="off"
                  defaultValue=""
                  onBlur={(e) => saveTypedApiKey(p.id, e.target)}
                  placeholder={savedKey ? t("settings.providers.savedKeyPlaceholder") : t("settings.providers.enterApiKey")}
                  className={`min-w-0 flex-1 ${SETTINGS_INPUT_CLASS}`}
                />
                {savedKey && (
                  <button type="button" onClick={() => saveKey(p.id, "api_key", "")}
                    className="px-3 py-2 border border-border bg-surface-muted hover:bg-surface text-danger rounded-md text-body font-medium">
                    {t("settings.providers.removeKey")}
                  </button>
                )}
              </div>
            </div>
          )}

          {ADDRESSES[p.id] && (
            <div className="mb-3">
              <label htmlFor={fieldId("base-url")} className="text-body text-text-muted">{t("settings.providers.baseUrl")}</label>
              <input
                id={fieldId("base-url")}
                defaultValue={config.providers?.[p.id]?.base_url || ""}
                placeholder={ADDRESSES[p.id]}
                onBlur={(e) => {
                  const value = e.target.value.trim();
                  if (value !== (config.providers?.[p.id]?.base_url || "")) void saveKey(p.id, "base_url", value);
                }}
                className={`mt-1 ${SETTINGS_INPUT_CLASS}`}
              />
            </div>
          )}

          {MODELS[p.id] && (
            <div className="mb-3">
              <label htmlFor={fieldId("model")} className="text-body text-text-muted">{t("settings.providers.model")}</label>
              <input
                key={config.providers?.[p.id]?.model ?? "default"}
                id={fieldId("model")}
                list={fieldId("models")}
                defaultValue={config.providers?.[p.id]?.model || ""}
                placeholder={MODELS[p.id][0]}
                onBlur={(e) => {
                  const value = e.target.value.trim();
                  // An empty field shows the default model, so it has to mean that one.
                  if (value !== (config.providers?.[p.id]?.model ?? "")) void saveKey(p.id, "model", value || null);
                }}
                className={`mt-1 ${SETTINGS_INPUT_CLASS}`}
              />
              <datalist id={fieldId("models")}>
                {MODELS[p.id].map(model => <option key={model} value={model} />)}
              </datalist>
            </div>
          )}

          <div className="flex flex-wrap items-center gap-3">
            <button type="button" onClick={() => handleTest(p.id)} data-provider-test={p.id}
              disabled={!!testing[p.id]} aria-busy={!!testing[p.id]}
              className="px-3 py-2 border border-border bg-surface-muted hover:bg-surface text-text rounded-md text-body font-medium disabled:opacity-60 disabled:cursor-wait">
              {testing[p.id] ? <span className="flex items-center gap-1.5"><Loader size={14} className="animate-spin" /> {t("settings.providers.testing")}</span> : t("settings.providers.testConnection")}
            </button>
            <div role="status" className="min-w-0">{results[p.id] && (
              <span className={clsx("flex min-w-0 items-center gap-1 text-body break-words", results[p.id].ok ? "text-success" : "text-danger")}>
                {results[p.id].ok ? <CheckCircle size={14} className="shrink-0" /> : <XCircle size={14} className="shrink-0" />}
                <span className="min-w-0 break-words">{results[p.id].ok ? t("settings.providers.connected") : results[p.id].message}</span>
              </span>
            )}</div>
          </div>
        </div>
        );
      })}
      <ModelPolicySettings providers={providers} config={config} onSave={saveSettings} />
    </div>
  );
}
