import { useEffect, useRef, useState } from "react";
import { toast } from "sonner";
import {
  AlertTriangle,
  Check,
  ChevronDown,
  ChevronUp,
  Copy,
  Eye,
  EyeOff,
  Loader2,
  Play,
  Plus,
  RefreshCw,
  Search,
  Square,
  Trash2,
} from "lucide-react";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import * as api from "@/lib/api";
import type {
  AccountMeta,
  ModelRelayConfigPatch,
  ModelRelayOfficialModel,
  ModelRelayOfficialModels,
  ModelRelayStatus,
  RelayModelsFileEntry,
  RelayModelsFileOverview,
  RelayModelsFileShape,
} from "@/lib/types";

interface FormDraft {
  port: string;
  accountId: string;
  concurrency: string;
  defaultModel: string;
  modelMapText: string;
  autoStart: boolean;
  scrub11128: boolean;
  retry11128: boolean;
}

interface LastWrite {
  backupPath: string | null;
  message: string;
  id: string;
  url: string;
  maxInputTokens: number;
  maxOutputTokens: number;
}

function draftFromStatus(s: ModelRelayStatus): FormDraft {
  return {
    port: String(s.port),
    accountId: s.accountId ?? "",
    concurrency: String(s.concurrency),
    defaultModel: s.defaultModel,
    modelMapText: JSON.stringify(s.modelMap ?? {}, null, 2),
    autoStart: s.autoStart,
    scrub11128: s.scrub11128,
    retry11128: s.retry11128,
  };
}

function errMsg(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

function fileName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
}

function formatTime(ms: number): string {
  return new Date(ms).toLocaleString("zh-CN", { hour12: false });
}

function shapeLabel(shape: RelayModelsFileShape): string {
  switch (shape) {
    case "array":
      return "裸数组";
    case "object-array":
      return "对象·数组";
    case "object-map":
      return "对象·映射";
    case "missing":
      return "文件不存在（首次写入将新建）";
    case "invalid":
      return "JSON 无效";
    case "unknown":
      return "结构无法识别";
  }
}

/** 与后端 `relay_port` 同口径：运行中以实际绑定端口为准，否则用配置端口。 */
function resolveRelayPort(status: ModelRelayStatus): number {
  if (status.running && status.url) {
    try {
      const parsed = new URL(status.url).port;
      if (parsed) return Number(parsed);
    } catch {
      // status.url 异常时回退配置端口。
    }
  }
  return status.port;
}

const BIND_ACCOUNT_HINT =
  "尚未绑定扣费账号：请在上方「账号与接口配置」的「扣费账号」下拉选择账号（选完自动保存），再点「刷新清单」。";

/** 官方清单错误文案：后端「请先绑定账号」转成可操作指引，其余错误原样透传；空值返回 null。 */
export function describeOfficialError(raw: string | null | undefined): string | null {
  const text = raw?.trim();
  if (!text) return null;
  if (text.startsWith("请先绑定账号")) return BIND_ACCOUNT_HINT;
  return text;
}

/** 已写入判定：存在 id 相同且由接口转换管理（指向当前端口）的 models.json 条目。 */
export function findWrittenOfficialEntry(
  entries: readonly RelayModelsFileEntry[] | null | undefined,
  modelId: string,
): RelayModelsFileEntry | undefined {
  return (entries ?? []).find((e) => e.id === modelId && e.managed);
}

/** 官方清单折叠态默认展示条数。 */
export const OFFICIAL_PREVIEW_COUNT = 6;
/** 官方清单展开后无搜索时的每页条数。 */
export const OFFICIAL_PAGE_SIZE = 20;

/** 置顶集合：默认模型（trim 非空）+ 已映射的外部模型名（不在清单里的也保留）。 */
export function pinnedOfficialModelIds(
  defaultModel: string,
  modelMap?: Record<string, string> | null,
): Set<string> {
  const pinned = new Set<string>();
  const dm = defaultModel.trim();
  if (dm) pinned.add(dm);
  for (const key of Object.keys(modelMap ?? {})) {
    if (key.trim()) pinned.add(key);
  }
  return pinned;
}

/** 稳定分区：置顶项按原相对顺序在前，其余保持原顺序；不修改入参，忽略清单里不存在的置顶 id。 */
export function orderOfficialModels(
  models: readonly ModelRelayOfficialModel[],
  pinnedIds: Set<string>,
): ModelRelayOfficialModel[] {
  const pinned: ModelRelayOfficialModel[] = [];
  const rest: ModelRelayOfficialModel[] = [];
  for (const m of models) {
    (pinnedIds.has(m.id) ? pinned : rest).push(m);
  }
  return [...pinned, ...rest];
}

/**
 * 搜索过滤：trim 后按空白切词并小写，每个词都须是 id 或 name 的子串（AND）。
 * 空/纯空白 query 视为无搜索，原样返回入参数组引用。
 */
export function filterOfficialModels(
  models: readonly ModelRelayOfficialModel[],
  query: string,
): readonly ModelRelayOfficialModel[] {
  const q = query.trim().toLowerCase();
  if (!q) return models;
  const terms = q.split(/\s+/);
  return models.filter((m) => {
    const id = m.id.toLowerCase();
    const name = (m.name ?? "").toLowerCase();
    return terms.every((t) => id.includes(t) || name.includes(t));
  });
}

export interface OfficialModelSelectionInput {
  models: readonly ModelRelayOfficialModel[];
  defaultModel: string;
  modelMap?: Record<string, string> | null;
  query: string;
  expanded: boolean;
  visibleCount: number;
}

export interface OfficialModelSelection {
  shown: ModelRelayOfficialModel[];
  total: number;
  matchedTotal: number;
  remaining: number;
  isSearching: boolean;
}

/** 官方清单展示选择：折叠取置顶后前 6 条；展开无搜索按 visibleCount 分页；搜索态一次给出全部命中。 */
export function selectOfficialModels({
  models,
  defaultModel,
  modelMap,
  query,
  expanded,
  visibleCount,
}: OfficialModelSelectionInput): OfficialModelSelection {
  const total = models.length;
  if (query.trim() !== "") {
    const matched = filterOfficialModels(models, query);
    return {
      shown: [...matched],
      total,
      matchedTotal: matched.length,
      remaining: 0,
      isSearching: true,
    };
  }
  const ordered = orderOfficialModels(models, pinnedOfficialModelIds(defaultModel, modelMap));
  const limit = expanded ? Math.max(0, visibleCount) : OFFICIAL_PREVIEW_COUNT;
  const shown = ordered.slice(0, limit);
  return {
    shown,
    total,
    matchedTotal: total,
    remaining: total - shown.length,
    isSearching: false,
  };
}

/** 生成可粘贴进 models.json 的配置片段（§5.5 契约，与后端 build_relay_entry 同口径）。 */
export function buildRelaySnippet(
  modelId: string,
  basePort: number,
  token: string,
  limits?: { maxInputTokens?: number; maxOutputTokens?: number },
): string {
  return JSON.stringify(
    {
      id: modelId,
      name: modelId,
      vendor: "Custom",
      url: `http://127.0.0.1:${basePort}/v1/chat/completions`,
      supportsToolCall: true,
      supportsImages: false,
      supportsReasoning: false,
      useCustomProtocol: true,
      maxInputTokens: limits?.maxInputTokens ?? 128000,
      maxOutputTokens: limits?.maxOutputTokens ?? 8192,
      apiKey: token,
    },
    null,
    2,
  );
}

export default function LocalRelayPage() {
  const [status, setStatus] = useState<ModelRelayStatus | null>(null);
  const [accounts, setAccounts] = useState<AccountMeta[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [showToken, setShowToken] = useState(false);
  const [draft, setDraft] = useState<FormDraft | null>(null);
  const [official, setOfficial] = useState<ModelRelayOfficialModels | null>(null);
  const [officialLoading, setOfficialLoading] = useState(false);
  const [officialError, setOfficialError] = useState<string | null>(null);
  const [officialRefreshing, setOfficialRefreshing] = useState(false);
  const [officialExpanded, setOfficialExpanded] = useState(false);
  const [officialQuery, setOfficialQuery] = useState("");
  const [officialVisibleCount, setOfficialVisibleCount] = useState(OFFICIAL_PAGE_SIZE);
  const [modelsFile, setModelsFile] = useState<RelayModelsFileOverview | null>(null);
  const [modelsFileError, setModelsFileError] = useState<string | null>(null);
  const [modelsFileBusy, setModelsFileBusy] = useState(false);
  const [writeError, setWriteError] = useState<string | null>(null);
  const [addIncludeApiKey, setAddIncludeApiKey] = useState(true);
  const [lastWrite, setLastWrite] = useState<LastWrite | null>(null);
  const [snippetModelId, setSnippetModelId] = useState("");
  const officialReqId = useRef(0);

  useEffect(() => {
    let cancelled = false;
    Promise.all([api.getModelRelayStatus(), api.getAccounts()])
      .then(([s, r]) => {
        if (cancelled) return;
        setStatus(s);
        setDraft(draftFromStatus(s));
        setAccounts(r.accounts);
      })
      .catch((e: unknown) => {
        if (cancelled) return;
        setLoadError(errMsg(e));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });

    // 官方清单与 models.json 概览只在桌面非演示模式拉取；失败互不阻塞主状态。
    if (!api.isDemoMode() && api.isDesktop()) {
      setOfficialLoading(true);
      api
        .getOfficialModels(false)
        .then((data) => {
          if (cancelled) return;
          setOfficial(data);
          setOfficialError(null);
        })
        .catch((e: unknown) => {
          if (cancelled) return;
          setOfficialError(errMsg(e));
        })
        .finally(() => {
          if (!cancelled) setOfficialLoading(false);
        });
      api
        .getRelayModelsFileOverview()
        .then((data) => {
          if (cancelled) return;
          setModelsFile(data);
          setModelsFileError(null);
        })
        .catch((e: unknown) => {
          if (cancelled) return;
          setModelsFileError(errMsg(e));
        });
    }

    return () => {
      cancelled = true;
    };
  }, []);

  async function runAction(fn: () => Promise<ModelRelayStatus>, okMsg?: string): Promise<boolean> {
    setBusy(true);
    try {
      const s = await fn();
      setStatus(s);
      setDraft(draftFromStatus(s));
      if (okMsg) toast.success(okMsg);
      return true;
    } catch (e) {
      toast.error(errMsg(e));
      try {
        const s = await api.getModelRelayStatus();
        setStatus(s);
        setDraft(draftFromStatus(s));
      } catch {
        // 保持既有状态展示，避免二次覆盖错误提示。
      }
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function onSave() {
    if (!draft) return;
    const p = Number(draft.port);
    if (!Number.isInteger(p) || p < 1024 || p > 65535) {
      toast.error("端口需为 1024..=65535 的整数");
      return;
    }
    if (draft.concurrency !== "1" && draft.concurrency !== "2") {
      toast.error("并发数仅支持 1 或 2");
      return;
    }
    let parsedMap: Record<string, string> = {};
    const text = draft.modelMapText.trim();
    if (text) {
      try {
        const parsed: unknown = JSON.parse(text);
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error("bad shape");
        for (const v of Object.values(parsed as Record<string, unknown>)) {
          if (typeof v !== "string") throw new Error("bad value");
        }
        parsedMap = parsed as Record<string, string>;
      } catch {
        toast.error("模型映射需为 {外部名: 模型名} 格式的 JSON 对象");
        return;
      }
    }
    const patch: ModelRelayConfigPatch = {
      port: p,
      accountId: draft.accountId,
      concurrency: Number(draft.concurrency),
      defaultModel: draft.defaultModel,
      autoStart: draft.autoStart,
      scrub11128: draft.scrub11128,
      retry11128: draft.retry11128,
      modelMap: parsedMap,
    };
    const saved = await runAction(() => api.updateModelRelayConfig(patch), "接口转换配置已保存");
    if (saved) void refreshOfficial();
  }

  /** 下拉选中账号即持久化 accountId（只提交该字段，不覆盖其他未保存编辑），成功后重拉官方清单。 */
  async function onAccountChange(accountId: string) {
    if (!draft || busy || api.isDemoMode()) return;
    const prev = draft.accountId;
    if (accountId === prev) return;
    setDraft({ ...draft, accountId });
    setBusy(true);
    try {
      const s = await api.updateModelRelayConfig({ accountId });
      setStatus(s);
      setDraft((d) => (d ? { ...d, accountId: s.accountId ?? "" } : d));
      toast.success("已保存扣费账号，正在刷新官方模型清单");
      void refreshOfficial();
    } catch (e) {
      toast.error(`保存扣费账号失败：${errMsg(e)}`);
      setDraft((d) => (d ? { ...d, accountId: prev } : d));
    } finally {
      setBusy(false);
    }
  }

  async function onTestConnection() {
    setBusy(true);
    try {
      const r = await api.testModelRelayConnection();
      toast.success(`本地连通正常（可用模型 ${r.models} 个）`);
    } catch (e) {
      toast.error(errMsg(e));
    } finally {
      setBusy(false);
    }
  }

  /** 重新拉取官方清单（刷新清单 / 保存配置 / 切换账号后调用）；只采用最后一次请求的结果。 */
  async function refreshOfficial() {
    const reqId = officialReqId.current + 1;
    officialReqId.current = reqId;
    setOfficialRefreshing(true);
    setOfficialError(null);
    try {
      const data = await api.getOfficialModels(true);
      if (reqId !== officialReqId.current) return;
      setOfficial(data);
    } catch (e) {
      if (reqId !== officialReqId.current) return;
      setOfficialError(errMsg(e));
    } finally {
      if (reqId === officialReqId.current) setOfficialRefreshing(false);
    }
  }

  async function onRefreshModelsFile() {
    try {
      const data = await api.getRelayModelsFileOverview();
      setModelsFile(data);
      setModelsFileError(null);
      setWriteError(null);
    } catch (e) {
      setModelsFileError(errMsg(e));
    }
  }

  async function onAddModel(model: ModelRelayOfficialModel) {
    const modelId = model.id.trim();
    if (!modelId || modelsFileBusy) return;
    setModelsFileBusy(true);
    setWriteError(null);
    try {
      const res = await api.addRelayModelToWorkBuddy({
        modelId,
        name: model.name ?? modelId,
        includeApiKey: addIncludeApiKey,
      });
      setModelsFile(res.overview);
      setModelsFileError(null);
      const actionLabel = res.written.action === "inserted" ? "写入" : "更新";
      setLastWrite({
        backupPath: res.backupPath,
        message: `已${actionLabel}模型 ${res.written.id}`,
        id: res.written.id,
        url: res.written.url,
        maxInputTokens: res.written.maxInputTokens,
        maxOutputTokens: res.written.maxOutputTokens,
      });
      toast.success(
        `已${actionLabel}模型 ${res.written.id}（备份：${res.backupPath ? fileName(res.backupPath) : "首次创建无需备份"}）`,
      );
    } catch (e) {
      const msg = errMsg(e);
      toast.error(`导入失败：${msg}`);
      setLastWrite(null);
      setWriteError(msg);
    } finally {
      setModelsFileBusy(false);
    }
  }

  async function onRemoveModel(entry: RelayModelsFileEntry) {
    if (modelsFileBusy) return;
    if (!entry.managed) {
      if (!window.confirm(`该条目地址为 ${entry.url}，并非当前接口转换端口；确定移除？`)) return;
    }
    setModelsFileBusy(true);
    setWriteError(null);
    try {
      const res = await api.removeRelayModelFromWorkBuddy(entry.id, entry.url);
      setModelsFile(res.overview);
      setModelsFileError(null);
      setLastWrite(null);
      toast.success(`已移除 ${entry.id}（备份：${res.backupPath ? fileName(res.backupPath) : "无"}）`);
    } catch (e) {
      const msg = errMsg(e);
      toast.error(`移除失败：${msg}`);
      setWriteError(msg);
      try {
        const overview = await api.getRelayModelsFileOverview();
        setModelsFile(overview);
        setModelsFileError(null);
      } catch {
        // 保留原列表与错误提示，等待用户手动重试。
      }
    } finally {
      setModelsFileBusy(false);
    }
  }

  async function copyText(text: string, okText: string) {
    try {
      await navigator.clipboard.writeText(text);
      toast.success(okText);
    } catch (e) {
      toast.error(`复制失败：${errMsg(e)}`);
    }
  }

  if (loading) {
    return (
      <div className="flex items-center gap-2 p-6 text-sm text-muted-foreground">
        <Loader2 className="size-4 animate-spin" />
        加载接口转换状态…
      </div>
    );
  }

  if (loadError && !status) {
    return (
      <div className="max-w-4xl space-y-4 p-4 sm:p-6">
        <Alert variant="destructive">
          <AlertTriangle />
          <AlertTitle>接口转换不可用</AlertTitle>
          <AlertDescription>
            <div>{loadError}</div>
            {!api.isDesktop() && !api.isDemoMode() && <div>接口转换仅提供于桌面版 App，webui 模式不支持。</div>}
          </AlertDescription>
        </Alert>
      </div>
    );
  }

  if (!status || !draft) return null;

  const demo = api.isDemoMode();
  const relayStatus = status;
  const actionDisabled = busy || demo;
  const canStart = Boolean(draft.accountId || status.accountId);
  const base = status.url ?? `http://127.0.0.1:${draft.port}`;
  const relayPort = resolveRelayPort(status);
  const relayToken = status.token;
  const relayBase = `${(status.url ?? `http://127.0.0.1:${status.port}`).replace(/\/+$/, "")}/v1`;

  const officialModels = official?.models ?? [];
  const officialSelection = selectOfficialModels({
    models: officialModels,
    defaultModel: status.defaultModel,
    modelMap: status.modelMap,
    query: officialQuery,
    expanded: officialExpanded,
    visibleCount: officialVisibleCount,
  });
  const officialSearchTrimmed = officialQuery.trim();
  const officialPayloadError =
    official && (official.source === "stale" || official.source === "none") ? official.error : null;
  const officialErrText = describeOfficialError(officialError ?? officialPayloadError);

  const shape = modelsFile?.shape;
  const shapeBlocksWrite = shape === "invalid" || shape === "unknown";
  const managedEntries = (modelsFile?.entries ?? []).filter((e) => e.managed);
  const otherLoopbackEntries = (modelsFile?.entries ?? []).filter((e) => e.loopback && !e.managed);
  const modelOptions = Array.from(
    new Set([...officialModels.map((m) => m.id), status.defaultModel].filter((id) => id.trim() !== "")),
  );
  const snippetModel =
    snippetModelId && modelOptions.includes(snippetModelId)
      ? snippetModelId
      : modelOptions.includes(status.defaultModel)
        ? status.defaultModel
        : (modelOptions[0] ?? "");
  const entryDisabled = modelsFileBusy || demo || shapeBlocksWrite;

  function copySnippet(modelId: string, okText: string) {
    const meta = officialModels.find((m) => m.id === modelId);
    return copyText(
      buildRelaySnippet(modelId, relayPort, relayToken, {
        maxInputTokens: meta?.maxInputTokens,
        maxOutputTokens: meta?.maxOutputTokens,
      }),
      okText,
    );
  }

  function toggleOfficialExpanded() {
    if (officialExpanded) {
      setOfficialExpanded(false);
      setOfficialQuery("");
      setOfficialVisibleCount(OFFICIAL_PAGE_SIZE);
    } else {
      setOfficialExpanded(true);
    }
  }

  function renderOfficialModel(m: ModelRelayOfficialModel) {
    const metaParts: string[] = [];
    if (m.credits != null) metaParts.push(`credits ×${m.credits}`);
    if (m.maxInputTokens != null) metaParts.push(`输入上限 ${m.maxInputTokens}`);
    if (m.maxOutputTokens != null) metaParts.push(`输出上限 ${m.maxOutputTokens}`);
    const writtenEntry = findWrittenOfficialEntry(modelsFile?.entries, m.id);
    return (
      <li
        key={m.id}
        className="grid grid-cols-1 gap-2 rounded-md border px-2.5 py-2 transition-colors hover:bg-muted/40 sm:grid-cols-[minmax(0,1fr)_auto] sm:items-center sm:gap-x-3"
      >
        <div className="min-w-0 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <code className="font-mono text-sm break-all">{m.id}</code>
            {m.name && m.name !== m.id && (
              <span className="text-xs text-muted-foreground">{m.name}</span>
            )}
            {m.id === relayStatus.defaultModel && <Badge variant="secondary">默认</Badge>}
            {Object.prototype.hasOwnProperty.call(relayStatus.modelMap ?? {}, m.id) && (
              <Badge variant="outline">已映射</Badge>
            )}
            {writtenEntry && <Badge variant="outline">已写入</Badge>}
          </div>
          {metaParts.length > 0 && (
            <p className="text-xs text-muted-foreground">{metaParts.join(" · ")}</p>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => void copyText(m.id, `已复制模型名 ${m.id}`)}
          >
            <Copy />复制模型名
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => void copySnippet(m.id, `已复制 ${m.id} 的配置片段`)}
          >
            <Copy />复制配置片段
          </Button>
          {writtenEntry ? (
            <Button
              type="button"
              size="sm"
              variant="outline"
              className="text-destructive hover:text-destructive"
              disabled={modelsFileBusy || demo}
              onClick={() => void onRemoveModel(writtenEntry)}
            >
              <Trash2 />移除
            </Button>
          ) : (
            <Button
              type="button"
              size="sm"
              disabled={modelsFileBusy || demo || shapeBlocksWrite}
              onClick={() => void onAddModel(m)}
            >
              <Plus />写入 models.json
            </Button>
          )}
        </div>
      </li>
    );
  }

  function renderEntry(entry: RelayModelsFileEntry) {
    return (
      <li
        key={`${entry.managed ? "managed" : "loopback"}-${entry.id}`}
        className="flex flex-wrap items-center gap-2 rounded-md border px-2.5 py-2"
      >
        <code className="font-mono text-sm">{entry.id}</code>
        {entry.name && entry.name !== entry.id && (
          <span className="text-xs text-muted-foreground">{entry.name}</span>
        )}
        {entry.apiKeyFormat === "encrypted" ? (
          <Badge variant="secondary">已加密 Key</Badge>
        ) : entry.apiKeyFormat === "plaintext" ? (
          <Badge variant="secondary">明文 Key</Badge>
        ) : (
          <Badge variant="outline">无 Key</Badge>
        )}
        <span className="min-w-0 flex-1 truncate text-xs text-muted-foreground" title={entry.url}>
          {entry.url}
        </span>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => void copyText(entry.id, `已复制模型名 ${entry.id}`)}
          >
            <Copy />复制模型名
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => void copySnippet(entry.id, `已复制 ${entry.id} 的配置片段`)}
          >
            <Copy />复制配置片段
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={entryDisabled}
            onClick={() => void onRemoveModel(entry)}
          >
            <Trash2 />
            {entry.managed ? "移除" : "移除…"}
          </Button>
        </div>
      </li>
    );
  }

  return (
    <div className="max-w-4xl space-y-4 p-4 sm:p-6">
      <div className="space-y-1">
        <div className="flex items-center gap-2">
          <h1 className="text-lg font-semibold">接口转换</h1>
          <Badge variant="secondary">beta</Badge>
        </div>
        <p className="text-sm text-muted-foreground">
          仅监听 127.0.0.1，把官方模型以 OpenAI / Anthropic（Claude Code）兼容接口转接给本机客户端
        </p>
      </div>

      {demo && (
        <Alert>
          <AlertTitle>截图演示模式</AlertTitle>
          <AlertDescription>当前为截图演示模式，展示虚构数据，操作按钮已禁用。</AlertDescription>
        </Alert>
      )}

      {status.lastError && (
        <Alert variant="destructive">
          <AlertTriangle />
          <AlertTitle>接口转换运行异常</AlertTitle>
          <AlertDescription>{status.lastError}</AlertDescription>
        </Alert>
      )}

      <Card>
        <CardHeader>
          <CardTitle>服务状态与凭据</CardTitle>
          <CardDescription>本地随机 Token 鉴权；更换 Token 后立即生效，无需重启服务。</CardDescription>
        </CardHeader>
        <CardContent className="space-y-5">
          <div className="space-y-2">
            <div className="flex flex-wrap items-center gap-2">
              {status.running ? (
                <>
                  <span className="size-2 rounded-full bg-emerald-500" />
                  <Badge variant="secondary">运行中</Badge>
                </>
              ) : (
                <Badge variant="outline">已停止</Badge>
              )}
              {status.running && status.url && (
                <>
                  <Input readOnly value={status.url} className="min-w-[200px] flex-1" />
                  <Button
                    type="button"
                    variant="outline"
                    onClick={() => void copyText(status.url ?? "", "已复制接口地址")}
                    disabled={busy}
                  >
                    <Copy />复制地址
                  </Button>
                </>
              )}
              {status.running ? (
                <Button
                  type="button"
                  variant="outline"
                  disabled={actionDisabled}
                  onClick={() => void runAction(api.stopModelRelay, "接口转换已停止")}
                >
                  <Square />停止接口转换
                </Button>
              ) : (
                <Button
                  type="button"
                  disabled={actionDisabled || !canStart}
                  onClick={() => void runAction(api.startModelRelay, "接口转换已启动")}
                >
                  {busy ? <Loader2 className="animate-spin" /> : <Play />}启动接口转换
                </Button>
              )}
            </div>
            {status.running ? (
              <p className="text-xs text-muted-foreground">
                当前并发上限 {status.concurrency} · 在途 {status.activeStreams} / 累计请求 {status.totalRequests}
              </p>
            ) : !canStart ? (
              <p className="text-xs text-muted-foreground">请先选择绑定账号并保存配置</p>
            ) : null}
          </div>

          <div className="space-y-2">
            <Label htmlFor="relay-token">本地 Token</Label>
            <div className="flex flex-wrap gap-2">
              <Input
                id="relay-token"
                type={showToken ? "text" : "password"}
                value={status.token}
                readOnly
                className="min-w-[200px] flex-1 font-mono"
              />
              <Button type="button" variant="outline" onClick={() => setShowToken((v) => !v)} disabled={busy}>
                {showToken ? <EyeOff /> : <Eye />}{showToken ? "隐藏" : "显示"}
              </Button>
              <Button
                type="button"
                variant="outline"
                onClick={() => void copyText(status.token, "已复制本地 Token")}
                disabled={busy}
              >
                <Copy />复制 Token
              </Button>
              <Button
                type="button"
                variant="outline"
                disabled={actionDisabled}
                onClick={() => {
                  if (!window.confirm("轮换后旧 Token 立即失效，需要更新各客户端配置。确定轮换？")) return;
                  setShowToken(false);
                  void runAction(api.rotateModelRelayToken, "已轮换本地 Token");
                }}
              >
                <RefreshCw />轮换 Token
              </Button>
            </div>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>账号与接口配置</CardTitle>
          <CardDescription>每次请求实时读取所选账号最新凭据，中继本身不会自动刷新凭据。</CardDescription>
        </CardHeader>
        <CardContent className="space-y-5">
          {!status.accountId && !draft.accountId && (
            <Alert>
              <AlertTitle>尚未绑定扣费账号</AlertTitle>
              <AlertDescription>尚未绑定扣费账号：请从下方「扣费账号」下拉选择账号（选中即自动保存），然后启动接口转换。</AlertDescription>
            </Alert>
          )}

          <div className="space-y-2">
            <Label>扣费账号</Label>
            <Select
              value={draft.accountId || undefined}
              disabled={busy || demo}
              onValueChange={(v) => void onAccountChange(v)}
            >
              <SelectTrigger>
                <SelectValue placeholder="选择用于扣费的账号" />
              </SelectTrigger>
              <SelectContent>
                {accounts
                  .filter((a) => typeof a.id === "string" && a.id !== "")
                  .map((a) => (
                    <SelectItem key={a.id} value={a.id}>
                      {(a.nickname || a.note || a.uid || a.id)}
                      {a.needsRelogin ? "（需重新登录）" : ""}
                    </SelectItem>
                  ))}
              </SelectContent>
            </Select>
          </div>

          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="relay-default-model">默认映射模型</Label>
              <Input
                id="relay-default-model"
                value={draft.defaultModel}
                placeholder="fast-model"
                onChange={(e) => setDraft({ ...draft, defaultModel: e.target.value })}
              />
              <p className="text-xs text-muted-foreground">
                客户端填 auto、留空或带 claude/gpt/gemini 等前缀的未知模型名时使用该默认模型（默认 fast-model）；
                官方清单里的模型真名会原样直通，不被改写；映射表命中的名字优先于一切（含官方真名）。
              </p>
            </div>
            <div className="space-y-2">
              <Label htmlFor="relay-port">监听端口</Label>
              <Input
                id="relay-port"
                type="number"
                value={draft.port}
                onChange={(e) => setDraft({ ...draft, port: e.target.value })}
              />
            </div>
          </div>

          <div className="space-y-2">
            <Label>并发数</Label>
            <div className="max-w-xs">
              <Select value={draft.concurrency} onValueChange={(v) => setDraft({ ...draft, concurrency: v })}>
                <SelectTrigger>
                  <SelectValue placeholder="选择并发数" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="1">1（推荐，最稳）</SelectItem>
                  <SelectItem value="2">2（少量加速）</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <p className="text-xs text-muted-foreground">
              默认 1 防高频并发触发风控；满载排队超过 60 秒将返回本地 429 稍后重试
            </p>
          </div>

          <div className="space-y-2">
            <Label htmlFor="relay-model-map">模型映射</Label>
            <textarea
              id="relay-model-map"
              value={draft.modelMapText}
              onChange={(e) => setDraft({ ...draft, modelMapText: e.target.value })}
              rows={5}
              spellCheck={false}
              className="flex w-full rounded-md border border-input bg-transparent px-3 py-2 font-mono text-xs shadow-xs outline-none focus-visible:ring-2 focus-visible:ring-ring/50"
            />
            <p className="text-xs text-muted-foreground">
              外部模型名 → 上游模型名（JSON 对象），例如 {`{"claude-sonnet-4-5":"fast-model"}`}；命中的外部名会优先原样映射（不要填 auto 作为目标值，指向 auto 的映射会被自动丢弃）
            </p>
          </div>

          <div className="space-y-3">
            <div className="flex items-center justify-between gap-4">
              <Label htmlFor="relay-auto-start">App 启动时自动开启接口转换</Label>
              <Switch
                id="relay-auto-start"
                checked={draft.autoStart}
                onCheckedChange={(v) => setDraft({ ...draft, autoStart: v })}
              />
            </div>
            <div className="flex items-center justify-between gap-4">
              <Label htmlFor="relay-scrub">主动清洗系统/助手提示词中的渠道敏感指纹（推荐开启）</Label>
              <Switch
                id="relay-scrub"
                checked={draft.scrub11128}
                onCheckedChange={(v) => setDraft({ ...draft, scrub11128: v })}
              />
            </div>
            <div className="space-y-1">
              <div className="flex items-center justify-between gap-4">
                <Label htmlFor="relay-retry">遇到 11128 渠道拒绝时自动重试两级头梯子（默认关闭；重开会多发最多 2 次请求）</Label>
                <Switch
                  id="relay-retry"
                  checked={draft.retry11128}
                  onCheckedChange={(v) => setDraft({ ...draft, retry11128: v })}
                />
              </div>
              <p className="text-xs text-muted-foreground">风控提醒：开启梯子会提高同一轮对话对上游的重试次数，可能增加触发频率限制的概率。</p>
            </div>
          </div>

          <div className="flex flex-wrap gap-2">
            <Button type="button" disabled={actionDisabled} onClick={() => void onSave()}>
              <Check />保存配置
            </Button>
            <Button type="button" variant="outline" disabled={actionDisabled} onClick={() => void onTestConnection()}>
              {busy ? <Loader2 className="animate-spin" /> : null}测试本地连通
            </Button>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div className="space-y-1.5">
              <CardTitle>官方可用模型</CardTitle>
              <CardDescription>
                从你的绑定账号实时拉取官方当前可用模型（与 <code>/v1/models</code> 及实际路由口径一致）；点「复制模型名」直接粘贴到客户端模型设置。
              </CardDescription>
            </div>
            {!demo && (
              <div className="flex flex-wrap items-center gap-2">
                {official?.variant === "ai" && <Badge variant="outline">国际版清单</Badge>}
                {official?.variant === "cn" && <Badge variant="outline">国内版清单</Badge>}
                {official?.source === "live" && <Badge variant="secondary">实时</Badge>}
                {official?.source === "cache" && <Badge variant="secondary">缓存·新鲜</Badge>}
                {official?.source === "stale" && (
                  <Badge variant="outline" className="border-amber-500/40 text-amber-700 dark:text-amber-300">
                    离线缓存（可能过期）
                  </Badge>
                )}
                <span className="text-xs text-muted-foreground">
                  更新于 {official && official.fetchedAt != null ? formatTime(official.fetchedAt) : "尚未拉取"}
                </span>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => void refreshOfficial()}
                  disabled={officialRefreshing || officialLoading}
                >
                  <RefreshCw className={officialRefreshing ? "animate-spin" : undefined} />
                  刷新清单
                </Button>
              </div>
            )}
          </div>
        </CardHeader>
        <CardContent className="space-y-3">
          {demo ? (
            <p className="text-xs text-muted-foreground">演示模式不拉取官方模型清单。</p>
          ) : officialLoading && !official ? (
            <div className="flex items-center gap-2 text-sm text-muted-foreground">
              <Loader2 className="size-4 animate-spin" />
              正在拉取官方模型清单…
            </div>
          ) : officialModels.length > 0 ? (
            <>
              {officialErrText && (
                <Alert variant="warning">
                  <AlertTriangle />
                  <AlertTitle>官方清单刷新失败，当前显示上次缓存</AlertTitle>
                  <AlertDescription>{officialErrText}</AlertDescription>
                </Alert>
              )}
              {officialExpanded && (
                <div className="flex flex-col gap-1 sm:flex-row sm:items-center sm:justify-between sm:gap-2">
                  <Label htmlFor="official-model-search" className="sr-only">
                    搜索官方模型
                  </Label>
                  <div className="relative w-full sm:max-w-xs">
                    <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
                    <Input
                      id="official-model-search"
                      type="search"
                      value={officialQuery}
                      onChange={(e) => setOfficialQuery(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Escape") setOfficialQuery("");
                      }}
                      placeholder="搜索模型名，如 sonnet / qwen"
                      className="h-8 max-w-xs max-sm:max-w-none pl-8"
                    />
                  </div>
                  <span className="text-xs text-muted-foreground">
                    匹配 {officialSelection.matchedTotal} / {officialSelection.total}
                  </span>
                </div>
              )}
              <div className="flex items-start gap-2">
                <Checkbox
                  id="relay-add-apikey"
                  checked={addIncludeApiKey}
                  onCheckedChange={(value) => setAddIncludeApiKey(value === true)}
                  disabled={modelsFileBusy || shapeBlocksWrite}
                  className="mt-0.5"
                />
                <div className="space-y-1">
                  <Label htmlFor="relay-add-apikey" className="font-normal">
                    写入时同时带上本地 Token 作为 apiKey（明文）
                  </Label>
                  <p className="text-xs text-muted-foreground">
                    客户端若只认加密信封，写入后调用会提示鉴权失败：此时取消勾选重新写入（不带 Key），或在客户端里手动粘贴 Key / 使用「复制配置片段」。
                  </p>
                </div>
              </div>
              <div className={officialExpanded ? "max-h-[340px] overflow-y-auto pr-1" : undefined}>
                <ul id="official-models-list" aria-label="官方可用模型" className="space-y-1.5">
                  {officialSelection.shown.map(renderOfficialModel)}
                </ul>
                {officialExpanded &&
                  officialSelection.isSearching &&
                  officialSelection.shown.length === 0 && (
                    <div
                      role="status"
                      aria-live="polite"
                      className="p-4 text-center text-sm text-muted-foreground"
                    >
                      <p>没有匹配「{officialSearchTrimmed}」的模型</p>
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="mt-2"
                        onClick={() => setOfficialQuery("")}
                      >
                        清空搜索
                      </Button>
                    </div>
                  )}
                {officialExpanded && officialSelection.remaining > 0 && (
                  <div className="mt-2">
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      onClick={() => setOfficialVisibleCount((c) => c + OFFICIAL_PAGE_SIZE)}
                    >
                      再显示 {OFFICIAL_PAGE_SIZE} 个（还剩 {officialSelection.remaining} 个）
                    </Button>
                  </div>
                )}
              </div>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  aria-expanded={officialExpanded}
                  aria-controls="official-models-list"
                  onClick={toggleOfficialExpanded}
                >
                  {officialExpanded ? <ChevronUp /> : <ChevronDown />}
                  {officialExpanded
                    ? `收起，只看常用 ${Math.min(OFFICIAL_PREVIEW_COUNT, officialSelection.total)} 个`
                    : `展开全部 ${officialSelection.total} 个模型`}
                </Button>
                <span className="text-xs text-muted-foreground">
                  显示 {officialSelection.shown.length} / {officialSelection.total}
                </span>
              </div>
              <p className="text-xs text-muted-foreground">
                共 {officialModels.length} 个官方模型（已过滤 auto / auto-chat / router / default-model 与已停用 disabled 条目；缺上限的条目保留，写入 models.json 时用默认上限兜底）；请求时这些真名会原样转发给对应档位上游，不会被默认映射改写。
              </p>
            </>
          ) : (
            <>
              {officialErrText && (
                <Alert variant="destructive">
                  <AlertTriangle />
                  <AlertTitle>官方清单不可用</AlertTitle>
                  <AlertDescription className="flex flex-wrap items-center gap-2">
                    <span>{officialErrText}</span>
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      onClick={() => void refreshOfficial()}
                      disabled={officialRefreshing}
                    >
                      重试
                    </Button>
                  </AlertDescription>
                </Alert>
              )}
              <div className="rounded-md border border-dashed px-4 py-6 text-center text-sm text-muted-foreground">
                官方清单为空或接口结构已变化，请点「刷新清单」重试；仍为空时请用下方「一键复制接入信息」手动配置。
              </div>
            </>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <div className="flex flex-wrap items-start justify-between gap-2">
            <div className="space-y-1.5">
              <CardTitle>已写入 WorkBuddy 自定义模型</CardTitle>
              <CardDescription>
                {
                  "只管理指向本机 127.0.0.1:<端口> 的条目；写入入口在上方「官方可用模型」列表每行右侧。写前自动备份到 .wb-switch/backups，不碰你其它条目。"
                }
              </CardDescription>
            </div>
            {!demo && (
              <Button
                type="button"
                size="sm"
                variant="outline"
                onClick={() => void onRefreshModelsFile()}
                disabled={modelsFileBusy}
              >
                <RefreshCw />刷新状态
              </Button>
            )}
          </div>
        </CardHeader>
        <CardContent className="space-y-4">
          {demo ? (
            <p className="text-xs text-muted-foreground">演示模式不读取或写入本机文件。</p>
          ) : (
            <>
              {!status.running && (
                <Alert>
                  <AlertTitle>接口转换当前未运行</AlertTitle>
                  <AlertDescription>条目可以先写入，但客户端调用会连接失败；建议先启动接口转换。</AlertDescription>
                </Alert>
              )}

              {modelsFileError && (
                <Alert variant="destructive">
                  <AlertTriangle />
                  <AlertTitle>读取 models.json 失败</AlertTitle>
                  <AlertDescription className="flex flex-wrap items-center gap-2">
                    <span>{modelsFileError}</span>
                    <Button type="button" size="sm" variant="outline" onClick={() => void onRefreshModelsFile()}>
                      重试
                    </Button>
                  </AlertDescription>
                </Alert>
              )}

              {modelsFile && (
                <div className="flex flex-wrap items-center gap-2 rounded-md bg-muted/40 px-3 py-2 text-xs">
                  <span className="min-w-0 flex-1 truncate font-mono" title={modelsFile.path}>
                    {modelsFile.path}
                  </span>
                  <Badge variant="outline">{shapeLabel(modelsFile.shape)}</Badge>
                  <span className="text-muted-foreground">共 {modelsFile.totalEntries} 条</span>
                  <span className="text-muted-foreground">另有 {modelsFile.externalCount} 条外部网关条目不受影响</span>
                </div>
              )}

              {modelsFile?.shape === "invalid" && (
                <Alert variant="destructive">
                  <AlertTriangle />
                  <AlertTitle>models.json 不是有效 JSON</AlertTitle>
                  <AlertDescription className="space-y-1">
                    <div>{modelsFile.error}</div>
                    <div>未做任何修改；请修复该文件或备份后删除它，再点「刷新状态」。</div>
                  </AlertDescription>
                </Alert>
              )}

              {modelsFile?.shape === "unknown" && (
                <Alert variant="destructive">
                  <AlertTriangle />
                  <AlertTitle>models.json 结构无法识别</AlertTitle>
                  <AlertDescription>
                    models.json 结构无法识别，未做任何修改。请使用上方「一键复制」手动配置。
                  </AlertDescription>
                </Alert>
              )}

              {modelsFile && (
                <>
                  <div className="space-y-1.5">
                    <p className="text-sm font-medium">
                      {`由接口转换管理（当前端口 127.0.0.1:${modelsFile.relayPort}）`}
                    </p>
                    {managedEntries.length === 0 ? (
                      <p className="text-xs text-muted-foreground">
                        尚未写入任何模型：请在上方「官方可用模型」列表点击模型右侧的「写入 models.json」。
                      </p>
                    ) : (
                      <ul className="space-y-1.5">{managedEntries.map(renderEntry)}</ul>
                    )}
                  </div>
                  {otherLoopbackEntries.length > 0 && (
                    <div className="space-y-1.5">
                      <p className="text-sm font-medium">其他本机地址条目（不由本开关管理）</p>
                      <ul className="space-y-1.5">{otherLoopbackEntries.map(renderEntry)}</ul>
                    </div>
                  )}
                </>
              )}

              {writeError && (
                <Alert variant="destructive">
                  <AlertTriangle />
                  <AlertTitle>models.json 操作失败</AlertTitle>
                  <AlertDescription>{writeError}</AlertDescription>
                </Alert>
              )}

              {lastWrite && (
                <Alert>
                  <AlertTitle>已写入 models.json</AlertTitle>
                  <AlertDescription className="space-y-2">
                    <div>
                      条目 <code className="font-mono">{lastWrite.id}</code> →{" "}
                      <code className="font-mono break-all">{lastWrite.url}</code>（上限{" "}
                      <code className="font-mono">{lastWrite.maxInputTokens}</code>/
                      <code className="font-mono">{lastWrite.maxOutputTokens}</code>）；备份文件：
                      <code className="font-mono break-all">{lastWrite.backupPath ?? "无（首次创建）"}</code>。
                      请先<strong>新开任务或刷新客户端的模型选择器</strong>；若未生效再重启 WorkBuddy。若重启后条目消失，说明客户端退出/启动时会重写 models.json，请退出 WorkBuddy 后再导入。
                    </div>
                    <Button type="button" size="sm" variant="outline" onClick={() => setLastWrite(null)}>
                      知道了
                    </Button>
                  </AlertDescription>
                </Alert>
              )}

              <p className="text-xs text-muted-foreground">
                建议先退出 WorkBuddy 客户端再导入，避免其退出时用内存配置覆盖刚写入的条目；写入为原子替换，期间客户端读取只会看到旧文件或新文件。
              </p>
            </>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>一键复制接入信息</CardTitle>
          <CardDescription>
            把下面三项填入客户端的「自定义模型 / 自定义接口」设置；或直接复制配置片段粘贴进 models.json。
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="space-y-2">
            <Label htmlFor="relay-copy-base">接口地址（OpenAI Base URL）</Label>
            <div className="flex flex-wrap gap-2">
              <Input
                id="relay-copy-base"
                readOnly
                value={relayBase}
                className="min-w-[200px] flex-1 font-mono"
              />
              <Button
                type="button"
                variant="outline"
                onClick={() => void copyText(relayBase, "已复制接口地址")}
                disabled={busy}
              >
                <Copy />复制地址
              </Button>
            </div>
          </div>

          <div className="space-y-2">
            <Label htmlFor="relay-copy-token">本地 Token（API Key）</Label>
            <div className="flex flex-wrap gap-2">
              <Input
                id="relay-copy-token"
                type="password"
                readOnly
                value={status.token}
                className="min-w-[200px] flex-1 font-mono"
              />
              <Button
                type="button"
                variant="outline"
                onClick={() => void copyText(status.token, "已复制本地 Token")}
                disabled={busy}
              >
                <Copy />复制 Key
              </Button>
            </div>
          </div>

          <div className="space-y-2">
            <Label>模型名</Label>
            <div className="flex flex-wrap gap-2">
              <div className="min-w-[200px] flex-1">
                <Select value={snippetModel || undefined} onValueChange={setSnippetModelId}>
                  <SelectTrigger>
                    <SelectValue placeholder="选择模型" />
                  </SelectTrigger>
                  <SelectContent>
                    {modelOptions.map((id) => (
                      <SelectItem key={id} value={id}>
                        {id}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <Button
                type="button"
                variant="outline"
                onClick={() => void copyText(snippetModel, `已复制模型名 ${snippetModel}`)}
                disabled={!snippetModel || busy}
              >
                <Copy />复制模型名
              </Button>
            </div>
          </div>

          <Button
            type="button"
            onClick={() => void copySnippet(snippetModel, `已复制配置片段（${snippetModel}）`)}
            disabled={!snippetModel || busy}
          >
            <Copy />复制配置片段
          </Button>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>客户端接入指引</CardTitle>
        </CardHeader>
        <CardContent className="space-y-3">
          <div className="space-y-1">
            <p className="text-sm font-medium">OpenAI 兼容 SDK</p>
            <pre className="overflow-x-auto rounded-md bg-muted/60 p-3 text-xs">{`base_url = ${base}/v1\napi_key = <你的本地 Token>\nmodel = auto（自动映射到默认模型 fast-model，或填映射表外部名）`}</pre>
          </div>
          <div className="space-y-1">
            <p className="text-sm font-medium">Claude Code</p>
            <pre className="overflow-x-auto rounded-md bg-muted/60 p-3 text-xs">{`ANTHROPIC_BASE_URL=${base}\nANTHROPIC_AUTH_TOKEN=<你的本地 Token>`}</pre>
          </div>
          <p className="text-xs text-muted-foreground">
            本接口仅绑定本机回环 127.0.0.1；请勿用端口转发/内网穿透把端口暴露到公网或局域网；若怀疑本地 Token 泄露请立即点「轮换 Token」。
          </p>
        </CardContent>
      </Card>
    </div>
  );
}
