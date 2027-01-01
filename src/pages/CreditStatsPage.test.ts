import { afterEach, beforeEach, describe, expect, it } from "vitest";

import {
  isStatisticsStale,
  persistedCollectedAt,
  rememberCollectedAt,
} from "./CreditStatsPage";

const THIRTY_MINUTES_MS = 30 * 60 * 1000;

describe("isStatisticsStale", () => {
  it("新鲜期内不刷新，满 30 分钟即视为过期", () => {
    const now = 1_000_000_000;
    expect(isStatisticsStale(now - 1, now)).toBe(false);
    expect(isStatisticsStale(now - (THIRTY_MINUTES_MS - 1), now)).toBe(false);
    expect(isStatisticsStale(now - THIRTY_MINUTES_MS, now)).toBe(true);
    expect(isStatisticsStale(now - THIRTY_MINUTES_MS * 3, now)).toBe(true);
  });

  it("没有采集记录（0）按过期处理；采集时刻在未来（时钟偏差）不误判过期", () => {
    expect(isStatisticsStale(0, 1_000_000)).toBe(true);
    expect(isStatisticsStale(-1, 1_000_000)).toBe(true);
    expect(isStatisticsStale(1_000_500, 1_000_000)).toBe(false);
  });
});

describe("跨会话采集时刻镜像", () => {
  const store = new Map<string, string>();
  const originalWindow = globalThis.window;

  beforeEach(() => {
    store.clear();
    const fakeLocalStorage = {
      getItem: (key: string) => store.get(key) ?? null,
      setItem: (key: string, val: string) => {
        store.set(key, String(val));
      },
      removeItem: (key: string) => {
        store.delete(key);
      },
      clear: () => store.clear(),
    };
    const fakeWindow = { localStorage: fakeLocalStorage };
    Object.defineProperty(globalThis, "window", {
      value: fakeWindow,
      writable: true,
      configurable: true,
    });
  });

  afterEach(() => {
    store.clear();
    Object.defineProperty(globalThis, "window", {
      value: originalWindow,
      writable: true,
      configurable: true,
    });
  });

  it("写入后读回同一采集时刻", () => {
    rememberCollectedAt(1_700_000_000_000);
    expect(persistedCollectedAt()).toBe(1_700_000_000_000);
  });

  it("非正数写入不落盘；损坏内容按未知（0）处理", () => {
    rememberCollectedAt(0);
    rememberCollectedAt(-5);
    expect(persistedCollectedAt()).toBe(0);

    store.set("wb-switch.credit-stats.collected-at", "not-a-number");
    expect(persistedCollectedAt()).toBe(0);
  });

  it("没有 window / localStorage 时降级为未知且不抛错", () => {
    Object.defineProperty(globalThis, "window", {
      value: undefined,
      writable: true,
      configurable: true,
    });
    expect(() => rememberCollectedAt(1_700_000_000_000)).not.toThrow();
    expect(persistedCollectedAt()).toBe(0);
  });
});
