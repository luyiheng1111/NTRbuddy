import { useSyncExternalStore } from "react";
import { listen } from "@tauri-apps/api/event";

import * as api from "@/lib/api";
import type { UpdateSnapshot } from "@/lib/types";

/**
 * 统一更新服务状态（Rust 单一真相源）。
 *
 * 托盘与前端弹窗读同一份快照：阶段与下载进度都由 Rust 经 `update-state` 事件推送，
 * 前端不再自己调用 JS 版 updater，也不再轮询检查更新。
 *
 * 模块级单例订阅：多个组件共用一条 `listen`；首次订阅时用 `update_state` 拉一次
 * 当前快照（覆盖「事件在挂载前已发出」的情形），订阅全部释放后解绑监听，
 * 再次订阅会重新拉取，不会漏状态。
 */

const IDLE_SNAPSHOT: UpdateSnapshot = {
  phase: "idle",
  latest: null,
  percent: null,
  message: null,
  checkedAt: null,
};

let snapshot: UpdateSnapshot = IDLE_SNAPSHOT;
const listeners = new Set<() => void>();
let unlisten: (() => void) | undefined;
/** 订阅代际：`start` / `stop` 都自增；迟到的 Promise 回调据此判断自己是否已作废。 */
let generation = 0;

function publish(next: UpdateSnapshot) {
  snapshot = next;
  for (const listener of listeners) listener();
}

/** 只读本机状态，不会发起网络检查。迟到的快照不能覆盖更新的推送。 */
export async function refreshUpdateState() {
  const current = generation;
  const before = snapshot;
  try {
    const state = await api.updateState();
    if (current === generation && before === snapshot && state) publish(state);
  } catch {
    // 保留上次快照，等待后续推送。
  }
}

async function start() {
  const current = ++generation;
  if (!api.isWebui() && !api.isDemoMode()) {
    try {
      // 先订阅再取快照，避免启动或退出轻量模式时漏掉检查结果。
      const stopListening = await listen<UpdateSnapshot>("update-state", (event) => {
        if (current === generation && event.payload) publish(event.payload);
      });
      if (current !== generation) {
        stopListening();
        return;
      }
      unlisten = stopListening;
    } catch {
      // 事件通道暂时不可用时仍可读取本机快照。
    }
  }
  if (current === generation) await refreshUpdateState();
}

function stop() {
  generation += 1;
  unlisten?.();
  unlisten = undefined;
}

function subscribe(onStoreChange: () => void): () => void {
  listeners.add(onStoreChange);
  if (listeners.size === 1) void start();
  return () => {
    listeners.delete(onStoreChange);
    if (listeners.size === 0) stop();
  };
}

function getSnapshot(): UpdateSnapshot {
  return snapshot;
}

/** 订阅当前更新状态快照（阶段 / 目标版本 / 下载进度 / 错误文案）。 */
export function useUpdateState(): UpdateSnapshot {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
