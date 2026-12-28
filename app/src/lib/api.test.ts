import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { getAutoRotateConfig, getCreditExpiry, getStatus, saveAutoRotateConfig } from "./api";
import type { AutoRotateConfig } from "./types";

/**
 * webui（浏览器）模式下的 HTTP 请求地址构造。
 *
 * `httpCall` 内部以相对路径发起请求（由 fetch 按页面来源解析），因此这里
 * 断言的是「传给 fetch 的 URL 是相对路径」，而不是浏览器解析后的绝对地址；
 * 修复目标即禁止出现写死的 `http://127.0.0.1:57890`。
 */

/** 让 `isWebui()` 成立的最小 window stub；origin 模拟 SSH 转发等非默认端口。 */
const PAGE_ORIGIN = "http://127.0.0.1:6100";

beforeEach(() => {
  vi.stubGlobal("window", { location: { origin: PAGE_ORIGIN } });
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

function stubFetch(impl?: (url: string, init?: RequestInit) => Promise<Response>) {
  const fetchMock = vi.fn(
    impl ??
      ((_url: string, _init?: RequestInit) =>
        Promise.resolve(
          new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        )),
  );
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

describe("webui httpCall URL 构造", () => {
  it("GET 请求走相对路径并携带查询串，不写死 127.0.0.1:57890", async () => {
    const fetchMock = stubFetch();

    await getStatus("ai");

    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe("/api/status?variant=ai");
    expect(init.method).toBe("GET");
    expect(init.body).toBeUndefined();
  });

  it("GET 无参数时不带查询串", async () => {
    const fetchMock = stubFetch();

    await getStatus();

    const [url] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe("/api/status");
  });

  it("POST 请求同样走相对路径并序列化请求体", async () => {
    const fetchMock = stubFetch();

    await getCreditExpiry("account-1");

    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe("/api/credits");
    expect(init.method).toBe("POST");
    expect(init.body).toBe(JSON.stringify({ accountId: "account-1" }));
  });

  it("服务不可达时错误文案带页面当前地址而非空地址", async () => {
    stubFetch(() => Promise.reject(new TypeError("Failed to fetch")));

    await expect(getStatus()).rejects.toHaveProperty(
      "message",
      `无法连接 codebuddy-ntr 服务（${PAGE_ORIGIN}），请先运行 \`codebuddy-ntr\``,
    );
  });

  it("页面来源为空或缺失时错误文案不含空括号或 undefined", async () => {
    vi.stubGlobal("window", { location: {} });
    stubFetch(() => Promise.reject(new TypeError("Failed to fetch")));

    await expect(getStatus()).rejects.toHaveProperty(
      "message",
      "无法连接 codebuddy-ntr 服务，请先运行 `codebuddy-ntr`",
    );
  });
});

describe("自动轮换配置", () => {
  const legacy = {
    enabled: true, check_interval_minutes: 15, cooldown_minutes: 90,
    min_gap_hours: 24, min_urgency_hours: 72, min_remaining_credits: 0, active_guard_minutes: 30,
  };
  const config: AutoRotateConfig = {
    ...legacy, strategy: "expiry_then_preferred", preferred_account_ids: ["a", "b", "c", "d"],
  };

  it("旧配置仍只按临期切换，保留原来的时间参数", async () => {
    stubFetch(async () => Response.json(legacy));
    expect(await getAutoRotateConfig()).toEqual({
      ...legacy, strategy: "expiry_only", preferred_account_ids: [],
    });
  });

  it("Web 端提交扁平配置并从响应中取回保存的值", async () => {
    const saved = { ...config, preferred_account_ids: ["a", "b"] };
    const fetchMock = stubFetch(async () => Response.json({ ok: true, config: saved }));
    expect(await saveAutoRotateConfig(config)).toEqual(saved);
    expect(fetchMock).toHaveBeenCalledWith("/api/rotate/config", expect.objectContaining({
      method: "POST", body: JSON.stringify(config),
    }));
  });

  it("桌面端仍使用 Tauri 的 config 参数并直接回读配置", async () => {
    const invoke = vi.fn().mockResolvedValue(config);
    vi.stubGlobal("window", { __TAURI_INTERNALS__: { invoke } });
    expect(await saveAutoRotateConfig(config)).toEqual(config);
    expect(invoke).toHaveBeenCalledWith("save_auto_rotate_config", { config }, undefined);
  });
});
