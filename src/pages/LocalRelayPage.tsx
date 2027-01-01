import { Fragment, useEffect, useRef, useState } from "react";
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
  Pencil,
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
  RelayModelEntrySettingsPatch,
  RelayModelsFileAddResult,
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
  supportsReasoning: boolean;
  onlyReasoning: boolean;
  supportsImages: boolean;
  supportsToolCall: boolean;
  reasoningEfforts: string[];
  defaultEffort: string | null;
}

/** 管理模块条目编辑器的本地表单状态（不随后台自动扫描重置）。 */
interface EntryEditorState {
  key: string;
  id: string;
  expectedUrl: string;
  name: string;
  /** 上下文长度下拉选中值：具体数字字符串（"300000"）或 "custom"。 */
  contextChoice: string;
  customMaxInput: string;
  maxOutputTokens: string;
  supportsToolCall: boolean;
  supportsImages: boolean;
  supportsReasoning: boolean;
  onlyReasoning: boolean;
  supportedEfforts: string[];
  defaultEffort: string;
  canDisableThinking: boolean;
  saving: boolean;
  error: string | null;
}

/** 管理模块「手动添加模型」表单状态。 */
interface AddFormState {
  modelId: string;
  name: string;
  /** "auto" | 具体数字字符串 | "custom"。 */
  maxInputTokens: string;
  customMaxInput: string;
  includeApiKey: boolean;
  saving: boolean;
  error: string | null;
}

const EMPTY_ADD_FORM: AddFormState = {
  modelId: "",
  name: "",
  maxInputTokens: "auto",
  customMaxInput: "",
  includeApiKey: true,
  saving: false,
  error: null,
};

/** models.json 管理模块自动扫描间隔（毫秒）。 */
export const MODELS_FILE_AUTO_SCAN_MS = 3000;

/**
 * 判断两次 models.json 概览是否等价（用于自动扫描去重：回复未变化时跳过 setState，避免每 3 秒整页重渲染）。
 * 概览只含原始字段与数组（无函数 / 时间戳），按序列化结果比较即可。
 */
export function sameModelsFileOverview(
  a: RelayModelsFileOverview | null,
  b: RelayModelsFileOverview | null,
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return JSON.stringify(a) === JSON.stringify(b);
}

function entryFileKey(entry: RelayModelsFileEntry): string {
  return `${entry.id}\u0000${entry.url}`;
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

/**
 * 常用分组分隔线位置：返回展示列表里最后一个「置顶或客户端常用」模型的下标（分隔线画在它后面）。
 * 置顶模型（defaultModel / modelMap 键）即使不在客户端默认清单里也被排在最上面，
 * 属于头部区域，不能被分隔线划到「其它模型」下方。
 * 没有常用模型、或常用模型已经排在末尾（下方没有其它模型）时返回 -1。
 */
export function featuredDividerIndex(
  models: readonly ModelRelayOfficialModel[],
  pinnedIds?: ReadonlySet<string>,
): number {
  let last = -1;
  for (let i = 0; i < models.length; i += 1) {
    if (models[i].clientListed || pinnedIds?.has(models[i].id)) last = i;
  }
  return last >= 0 && last < models.length - 1 ? last : -1;
}

const EFFORT_LABELS: Record<string, string> = {
  minimal: "低",
  low: "低",
  medium: "中",
  high: "高",
  xhigh: "超高",
  max: "极致",
};

/** 思考强度档位中文标签（与 WorkBuddy 客户端一致）。 */
export function effortLabel(level: string): string {
  return EFFORT_LABELS[level.trim().toLowerCase()] ?? level;
}

/** 倍率文案：0 → 免费，其余 ×{最多两位小数去掉尾随 0}；缺省返回 null。 */
export function describeCredits(credits: number | null | undefined): string | null {
  if (credits == null || !Number.isFinite(credits)) return null;
  if (credits === 0) return "免费";
  return `×${Number(credits.toFixed(2))}`;
}

/** 模型元信息行：倍率、token 上限与可选上下文长度。 */
export function officialModelMetaParts(m: ModelRelayOfficialModel): string[] {
  const parts: string[] = [];
  const credit = describeCredits(m.credits);
  if (credit) parts.push(credit === "免费" ? "倍率 免费" : `倍率 ${credit}`);
  if (m.maxInputTokens != null) parts.push(`输入上限 ${m.maxInputTokens}`);
  if (m.maxOutputTokens != null) parts.push(`输出上限 ${m.maxOutputTokens}`);
  const lengths = m.contextWindow?.supportedLengths ?? [];
  if (lengths.length > 1) parts.push(`可选上下文 ${lengths.map(formatTokenLimit).join(" / ")}`);
  return parts;
}

/** 能力行：思考档位（含默认档）、仅思考、图片输入、工具调用；官方没声明的不写。 */
export function officialModelCapabilityParts(m: ModelRelayOfficialModel): string[] {
  const parts: string[] = [];
  const efforts = (m.reasoning?.supportedEfforts ?? [])
    .map((e) => (typeof e === "string" ? e.trim() : ""))
    .filter((e) => e.length > 0);
  const defaultEffort = m.reasoning?.defaultEffort?.trim() || (efforts.length === 1 ? efforts[0] : "");
  if (efforts.length === 1 && defaultEffort && defaultEffort.toLowerCase() === efforts[0].toLowerCase()) {
    parts.push(`思考 固定 ${effortLabel(efforts[0])}`);
  } else if (efforts.length > 0) {
    let text = `思考 ${efforts.map(effortLabel).join("/")}`;
    if (defaultEffort) text += `（默认 ${effortLabel(defaultEffort)}）`;
    parts.push(text);
  } else if (m.supportsReasoning === true) {
    parts.push("支持思考（官方未声明档位）");
  }
  if (m.onlyReasoning === true) parts.push("仅思考模式");
  if (m.supportsImages === true) parts.push("图片输入");
  if (m.supportsToolCall === true) parts.push("工具调用");
  return parts;
}

/** 常见上下文长度预设（token）。 */
export const CONTEXT_LENGTH_PRESETS = [128_000, 200_000, 300_000, 600_000, 1_000_000];

/** 整数千分位展示（1,000,000）。 */
export function formatTokenLimit(n: number): string {
  return Number.isFinite(n) ? n.toLocaleString("en-US") : String(n);
}

/**
 * 可选上下文长度：官方 `contextWindow.supportedLengths` + 默认长度 + 官方上限 + 当前值 + 预设，升序去重。
 * 仅返回正整数。
 */
export function contextLengthOptions(
  meta: ModelRelayOfficialModel | null | undefined,
  current?: number | null,
): number[] {
  const values = new Set<number>();
  const add = (n: number | null | undefined) => {
    if (typeof n === "number" && Number.isFinite(n) && n > 0 && Number.isInteger(n)) values.add(n);
  };
  for (const n of meta?.contextWindow?.supportedLengths ?? []) add(n);
  add(meta?.contextWindow?.defaultLength ?? undefined);
  add(meta?.maxInputTokens);
  add(current ?? undefined);
  for (const n of CONTEXT_LENGTH_PRESETS) add(n);
  return [...values].sort((a, b) => a - b);
}

const EFFORT_ORDER = ["minimal", "low", "medium", "high", "xhigh", "max"];

/** 思考档位候选项：官方声明的档位 + 条目现有档位，按强度顺序排列。 */
export function effortOptionLevels(
  meta: ModelRelayOfficialModel | null | undefined,
  current: readonly string[] = [],
): string[] {
  const present = new Set<string>();
  for (const raw of [...(meta?.reasoning?.supportedEfforts ?? []), ...current]) {
    const level = typeof raw === "string" ? raw.trim() : "";
    if (level) present.add(level);
  }
  const ordered = EFFORT_ORDER.filter((level) => present.has(level));
  const extras = [...present].filter((level) => !EFFORT_ORDER.includes(level)).sort();
  return [...ordered, ...extras];
}

/** 条目设置摘要（上下文/输出上限、能力、思考档位）；未声明的字段不展示。 */
export function describeEntrySettings(entry: RelayModelsFileEntry): string[] {
  const parts: string[] = [];
  if (entry.maxInputTokens != null) parts.push(`上下文 ${formatTokenLimit(entry.maxInputTokens)}`);
  if (entry.maxOutputTokens != null) parts.push(`输出 ${formatTokenLimit(entry.maxOutputTokens)}`);
  const capParts = officialModelCapabilityParts({
    id: entry.id,
    supportsReasoning: entry.supportsReasoning ?? null,
    onlyReasoning: entry.onlyReasoning ?? null,
    supportsImages: entry.supportsImages ?? null,
    supportsToolCall: entry.supportsToolCall ?? null,
    reasoning: entry.reasoning ?? null,
  });
  parts.push(...capParts);
  if (entry.supportsToolCall === false) parts.push("不支持工具调用");
  return parts;
}

/** 解析上限输入：留空 → 0（表示不写该字段），否则须为 1..=100000000 的整数。 */
export function parseTokenLimitInput(
  raw: string,
): { ok: true; value: number } | { ok: false; error: string } {
  const text = raw.trim();
  if (text === "") return { ok: true, value: 0 };
  const n = Number(text);
  if (!Number.isInteger(n) || n < 1 || n > 100_000_000) {
    return { ok: false, error: "需为 1 ~ 100,000,000 的整数（留空表示不写该字段）" };
  }
  return { ok: true, value: n };
}

/** 生成可粘贴进 models.json 的配置片段（与后端 build_relay_entry 同口径：含能力与思考档位）。 */
export function buildRelaySnippet(
  modelId: string,
  basePort: number,
  token: string,
  meta?: ModelRelayOfficialModel | null,
): string {
  const supportsReasoning = Boolean(meta?.reasoning) || meta?.supportsReasoning === true;
  const entry: Record<string, unknown> = {
    id: modelId,
    name: meta?.name?.trim() || modelId,
    vendor: "Custom",
    url: `http://127.0.0.1:${basePort}/v1/chat/completions`,
    supportsToolCall: meta?.supportsToolCall ?? true,
    supportsImages: meta?.supportsImages ?? false,
    supportsReasoning,
    useCustomProtocol: true,
    maxInputTokens: meta?.maxInputTokens ?? 128000,
    maxOutputTokens: meta?.maxOutputTokens ?? 8192,
  };
  if (supportsReasoning && meta?.onlyReasoning === true) {
    entry.onlyReasoning = true;
  }
  if (supportsReasoning && meta?.reasoning) {
    const reasoning: Record<string, unknown> = {};
    const efforts = (meta.reasoning.supportedEfforts ?? [])
      .map((e) => (typeof e === "string" ? e.trim() : ""))
      .filter((e) => e.length > 0);
    const declaredDefault = meta.reasoning.defaultEffort?.trim() ?? "";
    const defaultEffort = declaredDefault || (efforts.length === 1 ? efforts[0] : "");
    if (defaultEffort) reasoning.defaultEffort = defaultEffort;
    if (efforts.length > 0) reasoning.supportedEfforts = efforts;
    if (meta.reasoning.canDisableThinking === false) reasoning.canDisableThinking = false;
    if (Object.keys(reasoning).length > 0) entry.reasoning = reasoning;
  }
  entry.apiKey = token;
  return JSON.stringify(entry, null, 2);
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
  const [lastScanAt, setLastScanAt] = useState<number | null>(null);
  const [editing, setEditing] = useState<EntryEditorState | null>(null);
  const [addOpen, setAddOpen] = useState(false);
  const [addForm, setAddForm] = useState<AddFormState>(EMPTY_ADD_FORM);
  const modelsFileBusyRef = useRef(false);
  const modelsFileRef = useRef<RelayModelsFileOverview | null>(null);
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
          setLastScanAt(Date.now());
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

  // models.json 自动扫描：每 3 秒读一次（页面不可见、写操作进行中或上一轮尚未返回时跳过），
  // 窗口获得焦点时立即补扫一次。返回值与上次相同时不 setState，避免空转导致每 3 秒整页重渲染。
  useEffect(() => {
    if (api.isDemoMode() || !api.isDesktop()) return;
    let cancelled = false;
    let inFlight = false;
    const scan = async () => {
      if (cancelled || inFlight || modelsFileBusyRef.current) return;
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      inFlight = true;
      try {
        const data = await api.getRelayModelsFileOverview();
        if (cancelled || modelsFileBusyRef.current) return;
        if (sameModelsFileOverview(modelsFileRef.current, data)) {
          // 概览未变化：只清错误提示（已是 null 时 React 会跳过重渲染），不刷新扫描时间避免空转重渲染。
          setModelsFileError(null);
          return;
        }
        modelsFileRef.current = data;
        setModelsFile(data);
        setModelsFileError(null);
        setLastScanAt(Date.now());
      } catch (e) {
        if (!cancelled) setModelsFileError(errMsg(e));
      } finally {
        inFlight = false;
      }
    };
    const timer = window.setInterval(() => void scan(), MODELS_FILE_AUTO_SCAN_MS);
    const onFocus = () => void scan();
    window.addEventListener("focus", onFocus);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
      window.removeEventListener("focus", onFocus);
    };
  }, []);

  useEffect(() => {
    modelsFileRef.current = modelsFile;
  }, [modelsFile]);

  useEffect(() => {
    modelsFileBusyRef.current = modelsFileBusy;
  }, [modelsFileBusy]);

  // 自动扫描发现正在编辑的条目被外部删除时，收起编辑器避免对着不存在的条目保存。
  useEffect(() => {
    if (!editing || !modelsFile) return;
    if (!(modelsFile.allEntries ?? []).some((e) => entryFileKey(e) === editing.key)) {
      setEditing(null);
    }
  }, [modelsFile, editing]);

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
      setLastScanAt(Date.now());
    } catch (e) {
      setModelsFileError(errMsg(e));
    }
  }

  function applyAddResult(res: RelayModelsFileAddResult) {
    setModelsFile(res.overview);
    setModelsFileError(null);
    setLastScanAt(Date.now());
    const actionLabel = res.written.action === "inserted" ? "写入" : "更新";
    setLastWrite({
      backupPath: res.backupPath,
      message: `已${actionLabel}模型 ${res.written.id}`,
      id: res.written.id,
      url: res.written.url,
      maxInputTokens: res.written.maxInputTokens,
      maxOutputTokens: res.written.maxOutputTokens,
      supportsReasoning: res.written.supportsReasoning,
      onlyReasoning: res.written.onlyReasoning,
      supportsImages: res.written.supportsImages,
      supportsToolCall: res.written.supportsToolCall,
      reasoningEfforts: res.written.reasoningEfforts,
      defaultEffort: res.written.defaultEffort,
    });
    toast.success(
      `已${actionLabel}模型 ${res.written.id}（备份：${res.backupPath ? fileName(res.backupPath) : "首次创建无需备份"}）`,
    );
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
      applyAddResult(res);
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
      setLastScanAt(Date.now());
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

  function openEditor(entry: RelayModelsFileEntry) {
    const current = entry.maxInputTokens ?? null;
    const efforts = (entry.reasoning?.supportedEfforts ?? []).filter((e) => typeof e === "string" && e.trim() !== "");
    setEditing({
      key: entryFileKey(entry),
      id: entry.id,
      expectedUrl: entry.url,
      name: entry.name ?? "",
      contextChoice: current != null ? String(current) : "custom",
      customMaxInput: "",
      maxOutputTokens: entry.maxOutputTokens != null ? String(entry.maxOutputTokens) : "",
      supportsToolCall: entry.supportsToolCall ?? true,
      supportsImages: entry.supportsImages ?? false,
      supportsReasoning: entry.supportsReasoning ?? Boolean(entry.reasoning),
      onlyReasoning: entry.onlyReasoning ?? false,
      supportedEfforts: [...efforts],
      defaultEffort: entry.reasoning?.defaultEffort ?? (efforts.length === 1 ? efforts[0] : ""),
      canDisableThinking: entry.reasoning?.canDisableThinking !== false,
      saving: false,
      error: null,
    });
  }

  function applyOfficialToEditor() {
    setEditing((cur) => {
      if (!cur) return cur;
      const meta = officialModels.find((m) => m.id === cur.id);
      if (!meta) return cur;
      const efforts = (meta.reasoning?.supportedEfforts ?? [])
        .map((e) => (typeof e === "string" ? e.trim() : ""))
        .filter((e) => e !== "");
      const supportsReasoning = Boolean(meta.reasoning) || meta.supportsReasoning === true;
      const defaultEffort =
        meta.reasoning?.defaultEffort?.trim() || (efforts.length > 0 ? efforts[0] : "");
      const ctx = meta.maxInputTokens ?? null;
      return {
        ...cur,
        name: meta.name?.trim() || cur.id,
        contextChoice: ctx != null ? String(ctx) : "custom",
        customMaxInput: ctx != null ? "" : cur.customMaxInput,
        maxOutputTokens:
          meta.maxOutputTokens != null ? String(meta.maxOutputTokens) : cur.maxOutputTokens,
        supportsToolCall: meta.supportsToolCall ?? true,
        supportsImages: meta.supportsImages ?? false,
        supportsReasoning,
        onlyReasoning: supportsReasoning && meta.onlyReasoning === true,
        supportedEfforts: efforts,
        defaultEffort,
        canDisableThinking: meta.reasoning?.canDisableThinking !== false,
        error: null,
      };
    });
  }

  async function saveEditor() {
    if (!editing || editing.saving || modelsFileBusy) return;
    const rawContext = editing.contextChoice === "custom" ? editing.customMaxInput : editing.contextChoice;
    const inLimit = parseTokenLimitInput(rawContext);
    if (!inLimit.ok) {
      setEditing({ ...editing, error: `上下文长度${inLimit.error}` });
      return;
    }
    const outLimit = parseTokenLimitInput(editing.maxOutputTokens);
    if (!outLimit.ok) {
      setEditing({ ...editing, error: `输出上限${outLimit.error}` });
      return;
    }
    const efforts = editing.supportedEfforts;
    const def = editing.defaultEffort.trim();
    if (editing.supportsReasoning && efforts.length > 0 && !efforts.includes(def)) {
      setEditing({ ...editing, error: "请选择默认思考档位（必须属于已勾选的思考档位）" });
      return;
    }
    const patch: RelayModelEntrySettingsPatch = {
      id: editing.id,
      expectedUrl: editing.expectedUrl,
      name: editing.name,
      maxInputTokens: inLimit.value,
      maxOutputTokens: outLimit.value,
      supportsToolCall: editing.supportsToolCall,
      supportsImages: editing.supportsImages,
      supportsReasoning: editing.supportsReasoning,
      onlyReasoning: editing.supportsReasoning && editing.onlyReasoning,
    };
    if (editing.supportsReasoning) {
      patch.reasoning = {
        supportedEfforts: efforts,
        defaultEffort: def || null,
        canDisableThinking: editing.canDisableThinking ? null : false,
      };
    }
    setEditing({ ...editing, saving: true, error: null });
    setModelsFileBusy(true);
    setWriteError(null);
    try {
      const res = await api.updateRelayModelEntry(patch);
      setModelsFile(res.overview);
      setModelsFileError(null);
      setLastScanAt(Date.now());
      setLastWrite(null);
      setEditing(null);
      toast.success(
        `已保存 ${editing.id} 的模型设置（备份：${res.backupPath ? fileName(res.backupPath) : "无"}）`,
      );
    } catch (e) {
      const msg = errMsg(e);
      setEditing((cur) => (cur ? { ...cur, saving: false, error: msg } : cur));
      setWriteError(msg);
      toast.error(`保存失败：${msg}`);
    } finally {
      setModelsFileBusy(false);
    }
  }

  async function onDeleteEntry(entry: RelayModelsFileEntry) {
    if (modelsFileBusy || api.isDemoMode()) return;
    const external = !entry.loopback;
    const promptText = external
      ? `「${entry.id}」指向外部网关（${entry.url || "未设置 url"}）。删除后 WorkBuddy 自定义模型列表里将不再有它（会先自动备份 models.json）。确定删除？`
      : `确定从 models.json 删除模型「${entry.id}」？会先自动备份 models.json。`;
    if (!window.confirm(promptText)) return;
    setModelsFileBusy(true);
    setWriteError(null);
    try {
      const res = await api.deleteRelayModelEntry(entry.id, entry.url, external);
      setModelsFile(res.overview);
      setModelsFileError(null);
      setLastScanAt(Date.now());
      setLastWrite(null);
      setEditing((cur) => (cur && cur.key === entryFileKey(entry) ? null : cur));
      toast.success(`已删除 ${entry.id}（备份：${res.backupPath ? fileName(res.backupPath) : "无"}）`);
    } catch (e) {
      const msg = errMsg(e);
      toast.error(`删除失败：${msg}`);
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

  async function onSubmitAdd() {
    if (addForm.saving || modelsFileBusy || api.isDemoMode()) return;
    const modelId = addForm.modelId.trim();
    if (!modelId) {
      setAddForm({ ...addForm, error: "请填写模型 ID" });
      return;
    }
    const rawContext =
      addForm.maxInputTokens === "custom"
        ? addForm.customMaxInput
        : addForm.maxInputTokens === "auto"
          ? ""
          : addForm.maxInputTokens;
    const ctx = parseTokenLimitInput(rawContext);
    if (!ctx.ok) {
      setAddForm({ ...addForm, error: `上下文长度${ctx.error}` });
      return;
    }
    setAddForm({ ...addForm, saving: true, error: null });
    setModelsFileBusy(true);
    setWriteError(null);
    try {
      const res = await api.addRelayModelToWorkBuddy({
        modelId,
        name: addForm.name.trim() || undefined,
        includeApiKey: addForm.includeApiKey,
        ...(ctx.value > 0 ? { maxInputTokens: ctx.value } : {}),
      });
      applyAddResult(res);
      setAddForm({ ...EMPTY_ADD_FORM, includeApiKey: addIncludeApiKey });
      setAddOpen(false);
    } catch (e) {
      const msg = errMsg(e);
      setAddForm((cur) => ({ ...cur, saving: false, error: msg }));
      setWriteError(msg);
      toast.error(`写入失败：${msg}`);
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
  const allFileEntries = modelsFile?.allEntries ?? [];
  const managedEntryCount = allFileEntries.filter((e) => e.managed).length;
  const addMeta = officialModels.find((m) => m.id === addForm.modelId.trim());
  const addContextOptions = contextLengthOptions(addMeta, null);
  const addContextValue =
    addForm.maxInputTokens === "auto" || addForm.maxInputTokens === "custom"
      ? addForm.maxInputTokens
      : addContextOptions.includes(Number(addForm.maxInputTokens))
        ? addForm.maxInputTokens
        : "auto";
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
  const lastWriteCaps = lastWrite
    ? officialModelCapabilityParts({
        id: lastWrite.id,
        supportsReasoning: lastWrite.supportsReasoning,
        onlyReasoning: lastWrite.onlyReasoning,
        supportsImages: lastWrite.supportsImages,
        supportsToolCall: lastWrite.supportsToolCall,
        reasoning: lastWrite.supportsReasoning
          ? {
              supportedEfforts: lastWrite.reasoningEfforts,
              defaultEffort: lastWrite.defaultEffort,
            }
          : null,
      })
    : [];

  function copySnippet(modelId: string, okText: string) {
    const meta = officialModels.find((m) => m.id === modelId);
    return copyText(
      buildRelaySnippet(modelId, relayPort, relayToken, meta ?? null),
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
    const metaParts = officialModelMetaParts(m);
    const capParts = officialModelCapabilityParts(m);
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
          {capParts.length > 0 && (
            <p className="text-xs text-muted-foreground">{capParts.join(" · ")}</p>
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
            <>
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={modelsFileBusy || demo || shapeBlocksWrite}
                title="用当前官方能力与思考档位覆盖重写该条目（旧版写入的条目可一键补全）"
                onClick={() => void onAddModel(m)}
              >
                <RefreshCw />更新配置
              </Button>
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
            </>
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

  function renderEntryEditor(ed: EntryEditorState) {
    const meta = officialModels.find((m) => m.id === ed.id);
    const currentCtx =
      ed.contextChoice === "custom" ? Number(ed.customMaxInput) || null : Number(ed.contextChoice);
    const ctxOptions = contextLengthOptions(meta, currentCtx);
    const ctxSelectValue =
      ed.contextChoice === "custom"
        ? "custom"
        : ctxOptions.includes(Number(ed.contextChoice))
          ? ed.contextChoice
          : "custom";
    const effortChoices = effortOptionLevels(meta, ed.supportedEfforts);
    const fieldBase = ed.id.replace(/[^a-zA-Z0-9_-]/g, "_");
    const toggleEffort = (level: string, checked: boolean) => {
      setEditing((cur) => {
        if (!cur) return cur;
        const next = checked
          ? [...cur.supportedEfforts, level]
          : cur.supportedEfforts.filter((x) => x !== level);
        let nextDefault = cur.defaultEffort;
        if (next.length === 1) nextDefault = next[0];
        else if (!next.includes(nextDefault)) nextDefault = next[0] ?? "";
        return { ...cur, supportedEfforts: next, defaultEffort: nextDefault, error: null };
      });
    };
    return (
      <div className="mt-3 space-y-3 rounded-md border bg-muted/30 p-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <p className="text-sm font-medium">编辑 {ed.id}</p>
          {meta && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={ed.saving || modelsFileBusy}
              onClick={applyOfficialToEditor}
            >
              <RefreshCw />套用官方能力
            </Button>
          )}
        </div>
        {ed.error && (
          <Alert variant="destructive">
            <AlertTriangle />
            <AlertTitle>保存失败</AlertTitle>
            <AlertDescription>{ed.error}</AlertDescription>
          </Alert>
        )}
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor={`edit-name-${fieldBase}`}>显示名称（留空则用模型 ID）</Label>
            <Input
              id={`edit-name-${fieldBase}`}
              value={ed.name}
              onChange={(e) => setEditing({ ...ed, name: e.target.value, error: null })}
              placeholder={ed.id}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor={`edit-out-${fieldBase}`}>输出上限 maxOutputTokens（留空 = 不写该字段）</Label>
            <Input
              id={`edit-out-${fieldBase}`}
              inputMode="numeric"
              value={ed.maxOutputTokens}
              onChange={(e) => setEditing({ ...ed, maxOutputTokens: e.target.value, error: null })}
              placeholder="例如 128000"
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor={`edit-ctx-${fieldBase}`}>上下文长度 maxInputTokens</Label>
            <Select
              value={ctxSelectValue}
              onValueChange={(v) => setEditing({ ...ed, contextChoice: v, error: null })}
            >
              <SelectTrigger id={`edit-ctx-${fieldBase}`}>
                <SelectValue placeholder="选择上下文长度" />
              </SelectTrigger>
              <SelectContent>
                {ctxOptions.map((n) => (
                  <SelectItem key={n} value={String(n)}>
                    {formatTokenLimit(n)} tokens
                  </SelectItem>
                ))}
                <SelectItem value="custom">自定义…</SelectItem>
              </SelectContent>
            </Select>
            {ctxSelectValue === "custom" && (
              <Input
                aria-label="自定义上下文长度"
                inputMode="numeric"
                value={ed.customMaxInput}
                onChange={(e) =>
                  setEditing({ ...ed, contextChoice: "custom", customMaxInput: e.target.value, error: null })
                }
                placeholder="留空 = 不写该字段（例如 300000）"
              />
            )}
          </div>
        </div>
        <div className="grid grid-cols-1 gap-2 sm:grid-cols-2">
          <label className="flex items-center gap-2 text-sm">
            <Checkbox
              checked={ed.supportsToolCall}
              onCheckedChange={(v) => setEditing({ ...ed, supportsToolCall: v === true, error: null })}
            />
            支持工具调用
          </label>
          <label className="flex items-center gap-2 text-sm">
            <Checkbox
              checked={ed.supportsImages}
              onCheckedChange={(v) => setEditing({ ...ed, supportsImages: v === true, error: null })}
            />
            支持图片输入
          </label>
          <label className="flex items-center gap-2 text-sm">
            <Checkbox
              checked={ed.supportsReasoning}
              onCheckedChange={(v) =>
                setEditing({ ...ed, supportsReasoning: v === true, error: null })
              }
            />
            支持思考（开启后可配置思考档位）
          </label>
          {ed.supportsReasoning && (
            <label className="flex items-center gap-2 text-sm">
              <Checkbox
                checked={ed.onlyReasoning}
                onCheckedChange={(v) => setEditing({ ...ed, onlyReasoning: v === true, error: null })}
              />
              仅思考模式
            </label>
          )}
        </div>
        {ed.supportsReasoning && (
          <div className="space-y-2.5 rounded-md border bg-background/60 p-2.5">
            <div className="space-y-1.5">
              <Label>支持的思考档位</Label>
              {effortChoices.length === 0 ? (
                <p className="text-xs text-muted-foreground">该模型没有可选档位（官方清单未声明，且条目里也无档位）。</p>
              ) : (
                <div className="flex flex-wrap gap-x-4 gap-y-2">
                  {effortChoices.map((level) => (
                    <label key={level} className="flex items-center gap-1.5 text-xs">
                      <Checkbox
                        checked={ed.supportedEfforts.includes(level)}
                        onCheckedChange={(v) => toggleEffort(level, v === true)}
                      />
                      {effortLabel(level)}（{level}）
                    </label>
                  ))}
                </div>
              )}
            </div>
            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label htmlFor={`edit-default-effort-${fieldBase}`}>默认思考档位</Label>
                <Select
                  value={ed.defaultEffort || undefined}
                  onValueChange={(v) => setEditing({ ...ed, defaultEffort: v, error: null })}
                  disabled={ed.supportedEfforts.length === 0}
                >
                  <SelectTrigger id={`edit-default-effort-${fieldBase}`}>
                    <SelectValue placeholder="先勾选支持的档位" />
                  </SelectTrigger>
                  <SelectContent>
                    {ed.supportedEfforts.map((level) => (
                      <SelectItem key={level} value={level}>
                        {effortLabel(level)}（{level}）
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <label className="flex items-center gap-2 self-end pb-2 text-xs">
                <Checkbox
                  checked={ed.canDisableThinking}
                  onCheckedChange={(v) => setEditing({ ...ed, canDisableThinking: v === true, error: null })}
                />
                允许在客户端关闭思考（取消勾选会写 canDisableThinking: false）
              </label>
            </div>
          </div>
        )}
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            size="sm"
            disabled={ed.saving || modelsFileBusy || demo || shapeBlocksWrite}
            onClick={() => void saveEditor()}
          >
            {ed.saving ? <Loader2 className="animate-spin" /> : <Check />}保存修改
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={ed.saving}
            onClick={() => setEditing(null)}
          >
            取消
          </Button>
          <span className="text-xs text-muted-foreground">
            只改名称/上限/能力/思考档位；url、apiKey 与其它未知字段原样保留，保存前自动备份。
          </span>
        </div>
      </div>
    );
  }

  function renderManagerEntry(entry: RelayModelsFileEntry) {
    const key = entryFileKey(entry);
    const isEditing = editing?.key === key;
    const settingsParts = describeEntrySettings(entry);
    return (
      <li key={key} className="rounded-md border px-2.5 py-2">
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div className="min-w-0 space-y-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <code className="font-mono text-sm break-all">{entry.id}</code>
              {entry.name && entry.name !== entry.id && (
                <span className="text-xs text-muted-foreground">{entry.name}</span>
              )}
              {entry.managed ? (
                <Badge variant="secondary">接口转换</Badge>
              ) : entry.loopback ? (
                <Badge variant="outline">本机其它</Badge>
              ) : (
                <Badge variant="outline">外部网关</Badge>
              )}
              {entry.apiKeyFormat === "encrypted" ? (
                <Badge variant="secondary">已加密 Key</Badge>
              ) : entry.apiKeyFormat === "plaintext" ? (
                <Badge variant="secondary">明文 Key</Badge>
              ) : (
                <Badge variant="outline">无 Key</Badge>
              )}
            </div>
            <p className="break-all font-mono text-xs text-muted-foreground">
              {entry.url || "（未设置 url）"}
            </p>
            {settingsParts.length > 0 && (
              <p className="text-xs text-muted-foreground">{settingsParts.join(" · ")}</p>
            )}
          </div>
          <div className="flex flex-wrap items-center gap-1.5">
            <Button
              type="button"
              size="sm"
              variant="outline"
              disabled={entryDisabled || isEditing}
              onClick={() => openEditor(entry)}
            >
              <Pencil />编辑
            </Button>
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
              className="text-destructive hover:text-destructive"
              disabled={entryDisabled}
              onClick={() => void onDeleteEntry(entry)}
            >
              <Trash2 />删除
            </Button>
          </div>
        </div>
        {isEditing && editing && renderEntryEditor(editing)}
      </li>
    );
  }

  function renderAddForm() {
    const meta = addMeta;
    return (
      <div className="space-y-3 rounded-md border bg-muted/30 p-3">
        {addForm.error && (
          <Alert variant="destructive">
            <AlertTriangle />
            <AlertTitle>添加失败</AlertTitle>
            <AlertDescription>{addForm.error}</AlertDescription>
          </Alert>
        )}
        <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label htmlFor="relay-add-model-id">模型 ID（写入 models.json 的 id）</Label>
            <Input
              id="relay-add-model-id"
              list="relay-add-model-id-options"
              value={addForm.modelId}
              onChange={(e) =>
                setAddForm({
                  ...addForm,
                  modelId: e.target.value,
                  maxInputTokens: "auto",
                  customMaxInput: "",
                  error: null,
                })
              }
              placeholder="官方模型真名，如 deepseek-v4.1-flash-sg"
            />
            <datalist id="relay-add-model-id-options">
              {officialModels.map((m) => (
                <option key={m.id} value={m.id} />
              ))}
            </datalist>
            <p className="text-xs text-muted-foreground">
              {meta
                ? "命中官方清单：会自动套用官方能力、思考档位与默认上限。"
                : "未命中官方清单：将创建仅支持工具调用的自定义条目，可在写入后再编辑能力与档位。"}
            </p>
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="relay-add-model-name">显示名称（可留空，默认用模型 ID）</Label>
            <Input
              id="relay-add-model-name"
              value={addForm.name}
              onChange={(e) => setAddForm({ ...addForm, name: e.target.value, error: null })}
              placeholder={addForm.modelId.trim() || "显示给用户看的名字"}
            />
          </div>
          <div className="space-y-1.5">
            <Label htmlFor="relay-add-context">上下文长度 maxInputTokens</Label>
            <Select
              value={addContextValue}
              onValueChange={(v) =>
                setAddForm({ ...addForm, maxInputTokens: v, customMaxInput: "", error: null })
              }
            >
              <SelectTrigger id="relay-add-context">
                <SelectValue placeholder="自动" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="auto">自动（官方上限，缺省 128,000）</SelectItem>
                {addContextOptions.map((n) => (
                  <SelectItem key={n} value={String(n)}>
                    {formatTokenLimit(n)} tokens
                  </SelectItem>
                ))}
                <SelectItem value="custom">自定义…</SelectItem>
              </SelectContent>
            </Select>
            {addContextValue === "custom" && (
              <Input
                aria-label="自定义上下文长度"
                inputMode="numeric"
                value={addForm.customMaxInput}
                onChange={(e) =>
                  setAddForm({ ...addForm, maxInputTokens: "custom", customMaxInput: e.target.value, error: null })
                }
                placeholder="例如 300000"
              />
            )}
          </div>
          <div className="flex items-start gap-2 pt-6">
            <Checkbox
              id="relay-add-include-key"
              checked={addForm.includeApiKey}
              onCheckedChange={(v) => setAddForm({ ...addForm, includeApiKey: v === true, error: null })}
            />
            <div className="space-y-1">
              <Label htmlFor="relay-add-include-key" className="font-normal">
                写入时带上本地 Token 作为 apiKey（明文）
              </Label>
              <p className="text-xs text-muted-foreground">
                客户端只认加密信封时取消勾选，或在客户端里手动粘贴本地 Token。
              </p>
            </div>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            size="sm"
            disabled={addForm.saving || modelsFileBusy || demo || shapeBlocksWrite}
            onClick={() => void onSubmitAdd()}
          >
            {addForm.saving ? <Loader2 className="animate-spin" /> : <Plus />}写入 models.json
          </Button>
          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={addForm.saving}
            onClick={() => {
              setAddOpen(false);
              setAddForm({ ...EMPTY_ADD_FORM, includeApiKey: addIncludeApiKey });
            }}
          >
            取消
          </Button>
          <span className="text-xs text-muted-foreground">
            写入地址固定为当前接口转换端口 http://127.0.0.1:{modelsFile?.relayPort ?? relayPort}/v1/chat/completions
          </span>
        </div>
      </div>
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
                从你的绑定账号实时拉取官方当前可用模型（与 <code>/v1/models</code> 及实际路由口径一致），带倍率、token 上限与思考档位/能力；写入 models.json 时会按官方能力写入思考档位、仅思考、图片与工具开关。点「复制模型名」可直接粘贴到客户端模型设置。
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
                  {(() => {
                    const dividerAfter = officialSelection.isSearching
                      ? -1
                      : featuredDividerIndex(
                          officialSelection.shown,
                          pinnedOfficialModelIds(status.defaultModel, status.modelMap),
                        );
                    return officialSelection.shown.map((m, i) => (
                      <Fragment key={m.id}>
                        {renderOfficialModel(m)}
                        {i === dividerAfter && (
                          <li
                            aria-hidden="true"
                            className="flex items-center gap-2 pt-1 text-xs text-muted-foreground"
                          >
                            <span className="h-px flex-1 bg-border" />
                            以下为其它模型（旧版 / 实验 / 非对话）
                            <span className="h-px flex-1 bg-border" />
                          </li>
                        )}
                      </Fragment>
                    ));
                  })()}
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
                共 {officialModels.length} 个官方模型（已过滤 auto / auto-chat / router / default-model 与已停用 disabled 条目；缺上限的条目保留，写入 models.json 时用默认上限兜底）；客户端模型选择器里的常用模型已按客户端顺序置顶，旧版 / 实验 / 非对话模型排在列表下方；请求时这些真名会原样转发给对应档位上游，不会被默认映射改写。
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
              <CardTitle>models.json 管理</CardTitle>
              <CardDescription>
                {
                  "自动扫描并管理 WorkBuddy 自定义模型文件：可编辑任意条目的上下文长度、输出上限、能力与思考档位，可手动添加或删除条目；由接口转换写入的条目在上方「官方可用模型」每行操作。写前自动备份到 .wb-switch/backups，永不显示 apiKey 值。"
                }
              </CardDescription>
            </div>
            {!demo && (
              <div className="flex flex-wrap items-center gap-2">
                <span className="text-xs text-muted-foreground">
                  自动扫描 每 {Math.round(MODELS_FILE_AUTO_SCAN_MS / 1000)} 秒
                  {lastScanAt != null
                    ? ` · 最近变更 ${new Date(lastScanAt).toLocaleTimeString("zh-CN", { hour12: false })}`
                    : ""}
                </span>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => {
                    setAddOpen((v) => !v);
                    setAddForm({ ...EMPTY_ADD_FORM, includeApiKey: addIncludeApiKey });
                  }}
                  disabled={modelsFileBusy || shapeBlocksWrite}
                >
                  <Plus />{addOpen ? "收起添加" : "添加模型"}
                </Button>
                <Button
                  type="button"
                  size="sm"
                  variant="outline"
                  onClick={() => void onRefreshModelsFile()}
                  disabled={modelsFileBusy}
                >
                  <RefreshCw />刷新状态
                </Button>
              </div>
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
                  <span className="text-muted-foreground">
                    接口转换 {managedEntryCount} 条 · 其它{" "}
                    {Math.max(0, modelsFile.totalEntries - managedEntryCount)} 条
                  </span>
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
                <div className="space-y-2">
                  {addOpen && renderAddForm()}
                  {allFileEntries.length === 0 ? (
                    <p className="text-xs text-muted-foreground">
                      models.json 里还没有带 id 的模型条目：可在上方「官方可用模型」列表点「写入 models.json」，或点右上角「添加模型」手动新建。
                    </p>
                  ) : (
                    <ul className="space-y-1.5">{allFileEntries.map(renderManagerEntry)}</ul>
                  )}
                </div>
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
                      <code className="font-mono">{lastWrite.maxOutputTokens}</code>
                      {lastWriteCaps.length > 0 && <>；{lastWriteCaps.join(" · ")}</>}）；备份文件：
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
                建议先退出 WorkBuddy 客户端再修改，避免其退出时用内存配置覆盖刚写入的条目；所有写入均为原子替换并先备份，自动扫描只读不写。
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
