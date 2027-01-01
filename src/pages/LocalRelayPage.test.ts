import { describe, expect, it } from "vitest";
import {
  adoptOfficialAddModelId,
  buildRelaySnippet,
  EMPTY_ADD_MODEL_INPUT,
  suggestAddModelId,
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

describe("新增模型输入框自动填充", () => {
  const officialWith = (...ids: string[]) => ({
    variant: "cn" as const,
    models: ids.map((id) => ({ id })),
    fetchedAt: 1,
    source: "live" as const,
    error: null,
    ttlSeconds: 300,
  });

  it("占位建议值：官方首项优先，其次默认模型，均无时为空", () => {
    expect(suggestAddModelId(officialWith("official-first", "official-second"), "fast-model")).toBe(
      "official-first",
    );
    expect(suggestAddModelId(null, "fast-model")).toBe("fast-model");
    expect(suggestAddModelId(officialWith(), "fast-model")).toBe("fast-model");
    expect(suggestAddModelId(null, undefined)).toBe("");
  });

  it("official 未到达时输入值保持为空（不使用 defaultModel 回填）", () => {
    expect(EMPTY_ADD_MODEL_INPUT).toEqual({ value: "", edited: false });
    expect(adoptOfficialAddModelId(EMPTY_ADD_MODEL_INPUT, null)).toEqual(EMPTY_ADD_MODEL_INPUT);
    expect(suggestAddModelId(null, "fast-model")).toBe("fast-model");
  });

  it("official 到达且用户未编辑时采用 official.models[0].id", () => {
    const adopted = adoptOfficialAddModelId(EMPTY_ADD_MODEL_INPUT, officialWith("m-official"));
    expect(adopted).toEqual({ value: "m-official", edited: false });
  });

  it("用户手输/清空后不再被 official 或后续渲染回填", () => {
    const cleared = { value: "", edited: true };
    expect(adoptOfficialAddModelId(cleared, officialWith("m-official"))).toEqual(cleared);
    const typed = { value: "my-model", edited: true };
    expect(adoptOfficialAddModelId(typed, officialWith("m-official"))).toEqual(typed);
    // 自动采用后再清空：edited=true 保持空值，允许重新手输。
    const adopted = adoptOfficialAddModelId(EMPTY_ADD_MODEL_INPUT, officialWith("m-official"));
    const clearedAfterAdopt = { value: "", edited: true };
    expect(adoptOfficialAddModelId(clearedAfterAdopt, officialWith("m-official"))).toEqual(
      clearedAfterAdopt,
    );
    expect(adoptOfficialAddModelId(adopted, officialWith("m-official"))).toEqual(adopted);
  });
});
