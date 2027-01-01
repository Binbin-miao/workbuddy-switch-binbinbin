import { describe, expect, it } from "vitest";
import type { ModelRelayOfficialModel, RelayModelsFileEntry, RelayModelsFileOverview } from "@/lib/types";
import {
  buildRelaySnippet,
  contextLengthOptions,
  describeCredits,
  describeEntrySettings,
  describeOfficialError,
  effortLabel,
  effortOptionLevels,
  featuredDividerIndex,
  filterOfficialModels,
  findWrittenOfficialEntry,
  formatTokenLimit,
  MODELS_FILE_AUTO_SCAN_MS,
  OFFICIAL_PAGE_SIZE,
  OFFICIAL_PREVIEW_COUNT,
  officialModelCapabilityParts,
  officialModelMetaParts,
  orderOfficialModels,
  parseTokenLimitInput,
  pinnedOfficialModelIds,
  sameModelsFileOverview,
  selectOfficialModels,
} from "./LocalRelayPage";

describe("buildRelaySnippet", () => {
  it("按 §5.5 契约生成默认 token 上限的配置片段", () => {
    const text = buildRelaySnippet("claude-sonnet-4-5", 17891, "tok-1");
    expect(JSON.parse(text)).toEqual({
      id: "claude-sonnet-4-5",
      name: "claude-sonnet-4-5",
      vendor: "Custom",
      url: "http://127.0.0.1:17891/v1/chat/completions",
      supportsToolCall: true,
      supportsImages: false,
      supportsReasoning: false,
      useCustomProtocol: true,
      maxInputTokens: 128000,
      maxOutputTokens: 8192,
      apiKey: "tok-1",
    });
  });

  it("命中官方清单时改用官方 token 上限与名称", () => {
    const parsed = JSON.parse(
      buildRelaySnippet("fast-model", 18000, "tok-2", {
        id: "fast-model",
        maxInputTokens: 200000,
        maxOutputTokens: 16000,
      }),
    );
    expect(parsed.maxInputTokens).toBe(200000);
    expect(parsed.maxOutputTokens).toBe(16000);
    expect(parsed.url).toBe("http://127.0.0.1:18000/v1/chat/completions");
    expect(parsed.name).toBe("fast-model");
  });

  it("带官方能力与思考档位时按 build_relay_entry 同口径写入", () => {
    const parsed = JSON.parse(
      buildRelaySnippet("deepseek-v4.1-flash-sg", 17891, "tok-3", {
        id: "deepseek-v4.1-flash-sg",
        name: "DeepSeek-V4.1-Flash",
        credits: 0.11,
        maxInputTokens: 1000000,
        maxOutputTokens: 128000,
        supportsReasoning: true,
        onlyReasoning: true,
        supportsImages: true,
        supportsToolCall: true,
        reasoning: { supportedEfforts: ["low", "high", "max"], defaultEffort: "high" },
      }),
    );
    expect(parsed).toEqual({
      id: "deepseek-v4.1-flash-sg",
      name: "DeepSeek-V4.1-Flash",
      vendor: "Custom",
      url: "http://127.0.0.1:17891/v1/chat/completions",
      supportsToolCall: true,
      supportsImages: true,
      supportsReasoning: true,
      onlyReasoning: true,
      useCustomProtocol: true,
      maxInputTokens: 1000000,
      maxOutputTokens: 128000,
      reasoning: { defaultEffort: "high", supportedEfforts: ["low", "high", "max"] },
      apiKey: "tok-3",
    });
  });

  it("canDisableThinking=false 显式写入；单档缺 defaultEffort 时回落该档", () => {
    const parsed = JSON.parse(
      buildRelaySnippet("m", 17891, "tok-4", {
        id: "m",
        supportsReasoning: true,
        supportsToolCall: false,
        supportsImages: false,
        reasoning: { supportedEfforts: ["medium"], canDisableThinking: false },
      }),
    );
    expect(parsed.supportsReasoning).toBe(true);
    expect(parsed.supportsToolCall).toBe(false);
    expect(parsed.supportsImages).toBe(false);
    expect(parsed.reasoning).toEqual({
      defaultEffort: "medium",
      supportedEfforts: ["medium"],
      canDisableThinking: false,
    });
    expect(parsed.onlyReasoning).toBeUndefined();
  });
});

describe("官方模型倍率与思考档位文案", () => {
  it("倍率：0 → 免费，x0.11 → ×0.11，缺省 null", () => {
    expect(describeCredits(0)).toBe("免费");
    expect(describeCredits(0.11)).toBe("×0.11");
    expect(describeCredits(1)).toBe("×1");
    expect(describeCredits(1.33)).toBe("×1.33");
    expect(describeCredits(null)).toBeNull();
    expect(describeCredits(undefined)).toBeNull();
    expect(describeCredits(Number.NaN)).toBeNull();
  });

  it("档位中文标签与 WorkBuddy 一致", () => {
    expect(effortLabel("low")).toBe("低");
    expect(effortLabel("medium")).toBe("中");
    expect(effortLabel("high")).toBe("高");
    expect(effortLabel("xhigh")).toBe("超高");
    expect(effortLabel("max")).toBe("极致");
    expect(effortLabel("weird")).toBe("weird");
  });

  it("元信息行展示倍率与上限", () => {
    expect(officialModelMetaParts({ id: "x", credits: 0.11, maxInputTokens: 1000000, maxOutputTokens: 128000 })).toEqual([
      "倍率 ×0.11",
      "输入上限 1000000",
      "输出上限 128000",
    ]);
    expect(officialModelMetaParts({ id: "x", credits: 0 })).toEqual(["倍率 免费"]);
    expect(officialModelMetaParts({ id: "x" })).toEqual([]);
  });

  it("能力行：多档带默认、单档标固定、仅思考/图片/工具逐项展示", () => {
    expect(
      officialModelCapabilityParts({
        id: "sg",
        supportsReasoning: true,
        onlyReasoning: true,
        supportsImages: true,
        supportsToolCall: true,
        reasoning: { supportedEfforts: ["low", "high", "max"], defaultEffort: "high" },
      }),
    ).toEqual(["思考 低/高/极致（默认 高）", "仅思考模式", "图片输入", "工具调用"]);
    expect(
      officialModelCapabilityParts({
        id: "fast-model",
        supportsReasoning: true,
        reasoning: { supportedEfforts: ["medium"], defaultEffort: "medium" },
      }),
    ).toEqual(["思考 固定 中"]);
    expect(
      officialModelCapabilityParts({ id: "p", supportsReasoning: true, supportsImages: true, supportsToolCall: true }),
    ).toEqual(["支持思考（官方未声明档位）", "图片输入", "工具调用"]);
    expect(officialModelCapabilityParts({ id: "bare" })).toEqual([]);
  });
});

describe("describeOfficialError", () => {
  it("空值返回 null", () => {
    expect(describeOfficialError(null)).toBeNull();
    expect(describeOfficialError(undefined)).toBeNull();
    expect(describeOfficialError("")).toBeNull();
    expect(describeOfficialError("   ")).toBeNull();
  });

  it("「请先绑定账号」改写为指向「账号与接口配置」的指引", () => {
    const text = describeOfficialError("请先绑定账号");
    expect(text).not.toBeNull();
    expect(text).toContain("账号与接口配置");
    expect(text).toContain("扣费账号");
    expect(text).not.toBe("请先绑定账号");
    // 带后缀的同类错误也走同一指引。
    expect(describeOfficialError("请先绑定账号：x")).toBe(text);
  });

  it("其他错误原样透传并去除首尾空白", () => {
    expect(describeOfficialError("官方清单接口返回 HTTP 500")).toBe("官方清单接口返回 HTTP 500");
    expect(describeOfficialError("  官方清单接口请求超时  ")).toBe("官方清单接口请求超时");
  });
});

describe("findWrittenOfficialEntry", () => {
  const entry = (over: Partial<RelayModelsFileEntry>): RelayModelsFileEntry => ({
    id: "m-1",
    name: "m-1",
    url: "http://127.0.0.1:17891/v1/chat/completions",
    managed: true,
    loopback: true,
    apiKeyFormat: "plaintext",
    ...over,
  });

  it("命中 id 相同且 managed 的条目并返回该条目（供移除时传 expectedUrl）", () => {
    const target = entry({ id: "claude-sonnet-4-5" });
    const entries = [entry({ id: "other" }), target];
    expect(findWrittenOfficialEntry(entries, "claude-sonnet-4-5")).toBe(target);
    expect(findWrittenOfficialEntry(entries, "other")?.id).toBe("other");
  });

  it("同 id 但非 managed（指向其它本机端口/非本机）不算已写入；id 不同不算", () => {
    const otherPort = entry({ id: "m-1", managed: false, loopback: true });
    expect(findWrittenOfficialEntry([otherPort], "m-1")).toBeUndefined();
    expect(findWrittenOfficialEntry([entry({ id: "m-1" })], "m-2")).toBeUndefined();
  });

  it("空值/未加载（null/undefined/空数组）返回 undefined", () => {
    expect(findWrittenOfficialEntry(null, "m-1")).toBeUndefined();
    expect(findWrittenOfficialEntry(undefined, "m-1")).toBeUndefined();
    expect(findWrittenOfficialEntry([], "m-1")).toBeUndefined();
  });
});

describe("官方模型列表折叠/搜索", () => {
  const makeModels = (count: number): ModelRelayOfficialModel[] =>
    Array.from({ length: count }, (_, i) => ({ id: `model-${String(i + 1).padStart(3, "0")}` }));

  const ids = (models: readonly ModelRelayOfficialModel[]) => models.map((m) => m.id);

  it("常量固定：折叠 6 条、每页 20 条", () => {
    expect(OFFICIAL_PREVIEW_COUNT).toBe(6);
    expect(OFFICIAL_PAGE_SIZE).toBe(20);
  });

  it("默认折叠：79 条只取前 6 条，剩余 73，非搜索态", () => {
    const models = makeModels(79);
    const sel = selectOfficialModels({
      models,
      defaultModel: "model-001",
      modelMap: {},
      query: "",
      expanded: false,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(sel.shown).toHaveLength(6);
    expect(ids(sel.shown)).toEqual(ids(models).slice(0, 6));
    expect(sel.total).toBe(79);
    expect(sel.remaining).toBe(73);
    expect(sel.isSearching).toBe(false);
  });

  it("默认模型与已映射模型置顶（含不在清单里的映射 key），组内保持原相对顺序", () => {
    const models = makeModels(5); // model-001 .. model-005
    const pinnedIds = pinnedOfficialModelIds(" model-004 ", {
      "model-002": "upstream-a",
      "ghost-model": "upstream-b",
    });
    expect(Array.from(pinnedIds).sort()).toEqual(["ghost-model", "model-002", "model-004"]);
    expect(pinnedOfficialModelIds("", null).size).toBe(0);
    expect(pinnedOfficialModelIds("   ", undefined).size).toBe(0);

    const ordered = orderOfficialModels(models, pinnedIds);
    // model-002 在 model-004 之前，保持原相对顺序；ghost-model 不在清单中被忽略。
    expect(ids(ordered)).toEqual(["model-002", "model-004", "model-001", "model-003", "model-005"]);
    expect(ids(models)).toEqual(["model-001", "model-002", "model-003", "model-004", "model-005"]);

    const sel = selectOfficialModels({
      models,
      defaultModel: "model-004",
      modelMap: { "model-002": "upstream-a", "ghost-model": "upstream-b" },
      query: "",
      expanded: false,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(ids(sel.shown)).toEqual(["model-002", "model-004", "model-001", "model-003", "model-005"]);
    expect(sel.total).toBe(5);
    expect(sel.remaining).toBe(0);
  });

  it("展开分页：visibleCount=20 → 20/剩余 59；40 → 40/剩余 39；≥ total 全部且剩余 0", () => {
    const models = makeModels(79);
    const run = (visibleCount: number) =>
      selectOfficialModels({
        models,
        defaultModel: "",
        modelMap: null,
        query: "",
        expanded: true,
        visibleCount,
      });

    const page1 = run(20);
    expect(page1.shown).toHaveLength(20);
    expect(page1.total).toBe(79);
    expect(page1.remaining).toBe(59);
    expect(page1.isSearching).toBe(false);

    const page2 = run(40);
    expect(page2.shown).toHaveLength(40);
    expect(page2.remaining).toBe(39);

    const all = run(100);
    expect(all.shown).toHaveLength(79);
    expect(all.remaining).toBe(0);

    const exact = run(79);
    expect(exact.shown).toHaveLength(79);
    expect(exact.remaining).toBe(0);
  });

  it("搜索：去空白+大小写不敏感、可匹配 name、多词 AND、空白 query 视为无搜索", () => {
    const models: ModelRelayOfficialModel[] = [
      { id: "claude-sonnet-4-5", name: "Claude Sonnet 4.5" },
      { id: "claude-opus-4", name: "Claude Opus 4" },
      { id: "gpt-4o", name: "GPT-4o" },
      { id: "m-nova", name: "Nova Pro" },
    ];

    expect(ids(filterOfficialModels(models, " SONNET "))).toEqual(["claude-sonnet-4-5"]);
    expect(ids(filterOfficialModels(models, "sonnet"))).toEqual(
      ids(filterOfficialModels(models, " SONNET ")),
    );
    // 只命中 name（id 里没有 nova-... 以外的词）。
    expect(ids(filterOfficialModels(models, "NOVA"))).toEqual(["m-nova"]);
    // AND：每个词都须命中。
    expect(ids(filterOfficialModels(models, "claude 4"))).toEqual([
      "claude-sonnet-4-5",
      "claude-opus-4",
    ]);
    expect(ids(filterOfficialModels(models, "claude sonnet"))).toEqual(["claude-sonnet-4-5"]);

    // 空白/空 query 视为无搜索，原样返回同一数组。
    expect(filterOfficialModels(models, "")).toBe(models);
    expect(filterOfficialModels(models, "   \t ")).toBe(models);
    const selBlank = selectOfficialModels({
      models,
      defaultModel: "",
      modelMap: null,
      query: "   ",
      expanded: true,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(selBlank.isSearching).toBe(false);
    expect(selBlank.total).toBe(4);
    expect(selBlank.matchedTotal).toBe(4);
    expect(selBlank.remaining).toBe(0);
  });

  it("搜索无命中：shown 为空、matchedTotal 0、remaining 0", () => {
    const models = makeModels(10);
    const sel = selectOfficialModels({
      models,
      defaultModel: "model-001",
      modelMap: {},
      query: "zzz-无此模型",
      expanded: true,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(sel.shown).toEqual([]);
    expect(sel.total).toBe(10);
    expect(sel.matchedTotal).toBe(0);
    expect(sel.remaining).toBe(0);
    expect(sel.isSearching).toBe(true);
  });

  it("搜索态一次给出全部命中，不分页、不截断", () => {
    const models = makeModels(30);
    for (const [expanded, visibleCount] of [
      [true, OFFICIAL_PAGE_SIZE],
      [false, OFFICIAL_PAGE_SIZE],
      [true, 5],
    ] as const) {
      const sel = selectOfficialModels({
        models,
        defaultModel: "",
        modelMap: null,
        query: " MODEL- ",
        expanded,
        visibleCount,
      });
      expect(sel.isSearching).toBe(true);
      expect(sel.shown).toHaveLength(30);
      expect(sel.matchedTotal).toBe(30);
      expect(sel.remaining).toBe(0);
    }
  });

  it("不修改入参数组；空清单与缺省字段照常处理", () => {
    const models: ModelRelayOfficialModel[] = [
      { id: "model-001", name: null },
      { id: "bare-model" },
      { id: "model-002", credits: null, maxInputTokens: undefined, maxOutputTokens: undefined },
    ];
    const snapshot = JSON.stringify(models);

    const pinned = pinnedOfficialModelIds("model-002", { "model-001": "x" });
    const ordered = orderOfficialModels(models, pinned);
    expect(ordered).not.toBe(models);
    expect(ids(ordered)).toEqual(["model-001", "model-002", "bare-model"]);

    const filtered = filterOfficialModels(models, "bare");
    expect(filtered).not.toBe(models);
    expect(ids(filtered)).toEqual(["bare-model"]);

    const sel = selectOfficialModels({
      models,
      defaultModel: "model-002",
      modelMap: { "model-001": "x" },
      query: "",
      expanded: false,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(ids(sel.shown)).toEqual(["model-001", "model-002", "bare-model"]);
    expect(sel.total).toBe(3);
    expect(sel.remaining).toBe(0);

    const selEmpty = selectOfficialModels({
      models: [],
      defaultModel: "model-001",
      modelMap: { "model-001": "x" },
      query: "",
      expanded: true,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(selEmpty.shown).toEqual([]);
    expect(selEmpty.total).toBe(0);
    expect(selEmpty.matchedTotal).toBe(0);
    expect(selEmpty.remaining).toBe(0);
    expect(selEmpty.isSearching).toBe(false);

    const selEmptySearch = selectOfficialModels({
      models: [],
      defaultModel: "",
      modelMap: null,
      query: "x",
      expanded: true,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(selEmptySearch.shown).toEqual([]);
    expect(selEmptySearch.matchedTotal).toBe(0);
    expect(selEmptySearch.isSearching).toBe(true);

    expect(JSON.stringify(models)).toBe(snapshot);
  });
});

describe("官方常用模型分组", () => {
  it("分隔线画在最后一个常用模型之后，旧/实验/非对话模型归到下方", () => {
    const models: ModelRelayOfficialModel[] = [
      { id: "fast-model", clientListed: true },
      { id: "balanced-model", clientListed: true },
      { id: "deep-model", clientListed: true },
      { id: "codewise-completions" },
      { id: "hunyuan-3b" },
    ];
    expect(featuredDividerIndex(models)).toBe(2);
  });

  it("没有常用模型、全部常用、或列表末尾才是常用模型时不画分隔线", () => {
    expect(featuredDividerIndex([{ id: "a" }, { id: "b" }])).toBe(-1);
    expect(
      featuredDividerIndex([
        { id: "a", clientListed: true },
        { id: "b", clientListed: true },
      ]),
    ).toBe(-1);
    expect(
      featuredDividerIndex([
        { id: "old" },
        { id: "a", clientListed: true },
      ]),
    ).toBe(-1);
    expect(featuredDividerIndex([])).toBe(-1);
  });

  it("置顶的非常用模型排在头部，分隔线画在它之后而不是把它划到「其它模型」", () => {
    const models: ModelRelayOfficialModel[] = [
      { id: "legacy-pinned" },
      { id: "fast-model", clientListed: true },
      { id: "codewise-completions" },
      { id: "hunyuan-3b" },
    ];
    // 未传置顶集：分隔线只认 clientListed，置顶旧模型会被划到「其它模型」上方（旧行为）。
    expect(featuredDividerIndex(models)).toBe(1);
    // 传入置顶集：置顶项与常用项同属头部，分隔线在 fast-model 之后。
    expect(featuredDividerIndex(models, new Set(["legacy-pinned"]))).toBe(1);
    // 置顶项排在常用项之后时，分隔线应后移到置顶项之后。
    const pinnedLast: ModelRelayOfficialModel[] = [
      { id: "fast-model", clientListed: true },
      { id: "legacy-pinned" },
      { id: "codewise-completions" },
    ];
    expect(featuredDividerIndex(pinnedLast, new Set(["legacy-pinned"]))).toBe(1);
    // 置顶项恰好排在末尾时不画分隔线。
    expect(
      featuredDividerIndex(
        [{ id: "fast-model", clientListed: true }, { id: "legacy-pinned" }],
        new Set(["legacy-pinned"]),
      ),
    ).toBe(-1);
  });

  it("折叠预览前 6 条全是常用模型时不出现分隔线，展开后才出现", () => {
    const all: ModelRelayOfficialModel[] = Array.from({ length: 10 }, (_, i) => ({
      id: `m${i}`,
      clientListed: i < 8,
    }));
    const collapsed = selectOfficialModels({
      models: all,
      defaultModel: "m0",
      modelMap: {},
      query: "",
      expanded: false,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(collapsed.shown).toHaveLength(OFFICIAL_PREVIEW_COUNT);
    expect(featuredDividerIndex(collapsed.shown)).toBe(-1);

    const expanded = selectOfficialModels({
      models: all,
      defaultModel: "m0",
      modelMap: {},
      query: "",
      expanded: true,
      visibleCount: OFFICIAL_PAGE_SIZE,
    });
    expect(featuredDividerIndex(expanded.shown)).toBe(7);
  });
});

describe("models.json 管理：上下文长度、档位与条目摘要", () => {
  it("自动扫描间隔固定为 3 秒", () => {
    expect(MODELS_FILE_AUTO_SCAN_MS).toBe(3000);
  });

  it("sameModelsFileOverview：内容相同的两份概览视为未变化（自动扫描跳过 setState）", () => {
    const makeOverview = (over: Partial<RelayModelsFileOverview> = {}): RelayModelsFileOverview => ({
      path: "C:/x/models.json",
      exists: true,
      shape: "array",
      error: null,
      totalEntries: 1,
      entries: [
        {
          id: "m-1",
          name: "m-1",
          url: "http://127.0.0.1:17891/v1/chat/completions",
          managed: true,
          loopback: true,
          apiKeyFormat: "plaintext",
          maxInputTokens: 128000,
        },
      ],
      allEntries: [],
      externalCount: 0,
      relayPort: 17891,
      ...over,
    });

    const a = makeOverview();
    const b = makeOverview();
    expect(b).not.toBe(a);
    expect(sameModelsFileOverview(a, b)).toBe(true);
    expect(sameModelsFileOverview(a, a)).toBe(true);
    expect(sameModelsFileOverview(null, null)).toBe(true);
    expect(sameModelsFileOverview(null, a)).toBe(false);
    expect(sameModelsFileOverview(a, null)).toBe(false);

    // 任一条目字段 / 计数 / 端口变化都必须被识别，不能漏刷 UI。
    expect(
      sameModelsFileOverview(
        a,
        makeOverview({
          entries: [{ ...a.entries[0], maxInputTokens: 200000 }],
        }),
      ),
    ).toBe(false);
    expect(sameModelsFileOverview(a, makeOverview({ relayPort: 18000 }))).toBe(false);
    expect(sameModelsFileOverview(a, makeOverview({ totalEntries: 2 }))).toBe(false);
    expect(sameModelsFileOverview(a, makeOverview({ error: "解析失败", shape: "invalid" }))).toBe(false);
  });

  it("元信息行追加官方可选上下文长度（多于一个才显示）", () => {
    const meta: ModelRelayOfficialModel = {
      id: "deepseek-v4.1-flash-sg",
      credits: 0.11,
      maxInputTokens: 1000000,
      maxOutputTokens: 128000,
      contextWindow: { defaultLength: 300000, supportedLengths: [300000, 1000000] },
    };
    expect(officialModelMetaParts(meta)).toEqual([
      "倍率 ×0.11",
      "输入上限 1000000",
      "输出上限 128000",
      "可选上下文 300,000 / 1,000,000",
    ]);
    // 只有一个长度或没有 contextWindow 时不显示。
    expect(
      officialModelMetaParts({ id: "x", contextWindow: { supportedLengths: [300000] } }),
    ).toEqual([]);
    expect(officialModelMetaParts({ id: "x", contextWindow: null })).toEqual([]);
  });

  it("contextLengthOptions：合并官方可选长度/默认长度/官方上限/当前值/预设并升序去重", () => {
    const meta: ModelRelayOfficialModel = {
      id: "m",
      maxInputTokens: 1000000,
      contextWindow: { defaultLength: 272000, supportedLengths: [272000, 600000, 1000000] },
    };
    expect(contextLengthOptions(meta, 150000)).toEqual([
      128000, 150000, 200000, 272000, 300000, 600000, 1000000,
    ]);
    // 没有官方元数据与当前值时只剩预设；非法值被忽略。
    expect(contextLengthOptions(null, null)).toEqual([128000, 200000, 300000, 600000, 1000000]);
    expect(
      contextLengthOptions({ id: "x", maxInputTokens: 0, contextWindow: { supportedLengths: [0, -1] } }, undefined),
    ).toEqual([128000, 200000, 300000, 600000, 1000000]);
  });

  it("formatTokenLimit 千分位展示", () => {
    expect(formatTokenLimit(1000000)).toBe("1,000,000");
    expect(formatTokenLimit(128000)).toBe("128,000");
    expect(formatTokenLimit(0)).toBe("0");
  });

  it("effortOptionLevels：官方档位 + 条目现有档位，按强度排序并去重", () => {
    const meta: ModelRelayOfficialModel = {
      id: "m",
      reasoning: { supportedEfforts: ["max", "low", "high"] },
    };
    expect(effortOptionLevels(meta, ["medium", "low", "custom", " "])).toEqual([
      "low",
      "medium",
      "high",
      "max",
      "custom",
    ]);
    expect(effortOptionLevels(null, [])).toEqual([]);
    expect(effortOptionLevels(null, ["high", "low", "high"])).toEqual(["low", "high"]);
  });

  it("describeEntrySettings：上限、思考档位/能力、不支持工具调用", () => {
    expect(
      describeEntrySettings({
        id: "sg",
        url: "http://127.0.0.1:17891/v1/chat/completions",
        managed: true,
        loopback: true,
        apiKeyFormat: "plaintext",
        maxInputTokens: 1000000,
        maxOutputTokens: 128000,
        supportsReasoning: true,
        onlyReasoning: true,
        supportsImages: true,
        supportsToolCall: true,
        reasoning: { supportedEfforts: ["low", "high", "max"], defaultEffort: "high" },
      }),
    ).toEqual([
      "上下文 1,000,000",
      "输出 128,000",
      "思考 低/高/极致（默认 高）",
      "仅思考模式",
      "图片输入",
      "工具调用",
    ]);
    // 空条目：不展示任何项。
    expect(
      describeEntrySettings({
        id: "bare",
        url: "",
        managed: false,
        loopback: false,
        apiKeyFormat: "missing",
      }),
    ).toEqual([]);
    expect(
      describeEntrySettings({
        id: "no-tools",
        url: "https://ext.example.com/v1",
        managed: false,
        loopback: false,
        apiKeyFormat: "encrypted",
        supportsToolCall: false,
        supportsReasoning: true,
      }),
    ).toEqual(["支持思考（官方未声明档位）", "不支持工具调用"]);
  });

  it("parseTokenLimitInput：留空 → 0（不写字段），1..=100000000 整数通过，其余报错", () => {
    expect(parseTokenLimitInput("")).toEqual({ ok: true, value: 0 });
    expect(parseTokenLimitInput("   ")).toEqual({ ok: true, value: 0 });
    expect(parseTokenLimitInput("300000")).toEqual({ ok: true, value: 300000 });
    expect(parseTokenLimitInput(" 100000000 ")).toEqual({ ok: true, value: 100000000 });
    for (const bad of ["0", "-1", "1.5", "100000001", "abc", "1e9x", "300,000"]) {
      expect(parseTokenLimitInput(bad).ok).toBe(false);
    }
  });
});
