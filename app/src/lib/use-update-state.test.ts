import { useSyncExternalStore } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { listen } from "@tauri-apps/api/event";

import * as api from "./api";
import type { UpdateSnapshot } from "./types";
import { refreshUpdateState, useUpdateState } from "./use-update-state";

vi.mock("react", () => ({ useSyncExternalStore: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn() }));
vi.mock("./api", () => ({
  isWebui: () => false,
  isDemoMode: () => false,
  updateState: vi.fn(),
}));

const idle: UpdateSnapshot = {
  phase: "idle", latest: null, message: null, percent: null, checkedAt: null,
};
const available: UpdateSnapshot = {
  ...idle, phase: "available", latest: "0.1.74", canInstall: false, checkedAt: 123,
};

// 分别模拟侧栏和设置页对同一外部状态的订阅，无需启动桌面应用。
const cleanups: Array<() => void> = [];
function mount() {
  useUpdateState();
  const [subscribe, read] = vi.mocked(useSyncExternalStore).mock.calls[0];
  const unsubscribe = subscribe(vi.fn());
  cleanups.push(unsubscribe);
  return read;
}

afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup();
  vi.resetAllMocks();
});

describe("桌面更新状态", () => {
  it("多个入口共用监听，迟到的启动快照不会盖掉新版推送", async () => {
    vi.mocked(listen).mockResolvedValue(() => {});
    let finish!: (state: UpdateSnapshot) => void;
    vi.mocked(api.updateState).mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    const sidebar = mount();
    const settings = mount();
    await Promise.resolve();
    expect(listen).toHaveBeenCalledTimes(1);
    expect(api.updateState).toHaveBeenCalledTimes(1);
    const [name, onEvent] = vi.mocked(listen).mock.calls[0];
    expect(name).toBe("update-state");
    onEvent({ event: name, id: 1, payload: available });
    finish(idle);
    await Promise.resolve();
    expect(sidebar()).toEqual(available);
    expect(settings()).toEqual(available);
  });

  it("退出轻量模式后，已失效的监听不能覆盖新窗口的状态", async () => {
    const stopOld = vi.fn();
    vi.mocked(listen).mockResolvedValueOnce(stopOld).mockResolvedValueOnce(() => {});
    vi.mocked(api.updateState).mockResolvedValue(available);
    mount();
    cleanups.pop()!();
    const read = mount();
    await Promise.resolve();
    await Promise.resolve();
    const [name, staleEvent] = vi.mocked(listen).mock.calls[0];
    staleEvent({ event: name, id: 1, payload: idle });
    expect(stopOld).toHaveBeenCalledOnce();
    expect(api.updateState).toHaveBeenCalledOnce();
    expect(read()).toEqual(available);
  });

  it("事件注册失败后，手动检查仍可从本机重新读取结果", async () => {
    vi.mocked(listen).mockRejectedValue(new Error("unavailable"));
    vi.mocked(api.updateState).mockResolvedValueOnce(idle).mockResolvedValueOnce(available);
    const read = mount();
    await Promise.resolve();
    await Promise.resolve();
    expect(read()).toEqual(idle);
    await refreshUpdateState();
    expect(read()).toEqual(available);
  });
});
