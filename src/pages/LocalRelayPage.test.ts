import { describe, expect, it } from "vitest";
import type { ModelRelayOfficialModel, RelayModelsFileEntry } from "@/lib/types";
import {
  buildRelaySnippet,
  describeOfficialError,
  filterOfficialModels,
  findWrittenOfficialEntry,
  OFFICIAL_PAGE_SIZE,
  OFFICIAL_PREVIEW_COUNT,
  orderOfficialModels,
  pinnedOfficialModelIds,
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

  it("命中官方清单时改用官方 token 上限", () => {
    const parsed = JSON.parse(
      buildRelaySnippet("fast-model", 18000, "tok-2", {
        maxInputTokens: 200000,
        maxOutputTokens: 16000,
      }),
    );
    expect(parsed.maxInputTokens).toBe(200000);
    expect(parsed.maxOutputTokens).toBe(16000);
    expect(parsed.url).toBe("http://127.0.0.1:18000/v1/chat/completions");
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
