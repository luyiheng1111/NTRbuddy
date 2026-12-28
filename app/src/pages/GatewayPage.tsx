import { useEffect, useMemo, useRef, useState } from "react";
import {
  CircleAlert,
  Copy,
  Loader2,
  Network,
  Play,
  RefreshCw,
  Send,
  Square,
  Terminal,
} from "lucide-react";
import { toast } from "sonner";

import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tabs, TabsList, TabsTrigger } from "@/components/ui/tabs";
import * as api from "@/lib/api";
import type { GatewayOverview, RotateStatus } from "@/lib/types";
import { cn } from "@/lib/utils";

/** 面板：概览 / 账号池 / 模型 / 对话测试 / 请求日志 / 设置。 */
type PanelKey = "overview" | "models" | "chat" | "settings";

const PANELS: { key: PanelKey; label: string }[] = [
  { key: "overview", label: "概览" },
  { key: "models", label: "模型" },
  { key: "chat", label: "对话测试" },
  { key: "settings", label: "设置" },
];

/** 毫秒 → 人读时长。 */
function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return "0 秒";
  const seconds = Math.floor(ms / 1000);
  if (seconds < 60) return `${seconds} 秒`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes} 分 ${seconds % 60} 秒`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} 小时 ${minutes % 60} 分`;
  return `${Math.floor(hours / 24)} 天 ${hours % 24} 小时`;
}

/** 复制一段地址到剪贴板，并给出反馈。 */
async function copyText(text: string) {
  try {
    await navigator.clipboard.writeText(text);
    toast.success("已复制", { description: text });
  } catch {
    toast.error("复制失败", { description: "请手动选中复制" });
  }
}

export default function GatewayPage() {
  const [panel, setPanel] = useState<PanelKey>("overview");
  const [overview, setOverview] = useState<GatewayOverview | null>(null);
  const [rotateStatus, setRotateStatus] = useState<RotateStatus | null>(null);
  const [acpModelIds, setAcpModelIds] = useState<string[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const refreshSequence = useRef(0);

  // 设置面板的草稿
  const [defaultModel, setDefaultModel] = useState<string>("");

  // 对话测试
  const [protocol, setProtocol] = useState<"openai" | "anthropic">("openai");
  const [chatModel, setChatModel] = useState<string>("");
  const [chatInput, setChatInput] = useState("你好，用一句话介绍你自己。");
  const [chatOutput, setChatOutput] = useState("");
  const [chatStream, setChatStream] = useState(true);
  const [chatting, setChatting] = useState(false);
  const abortRef = useRef<AbortController | null>(null);

  async function refresh(silent = false) {
    const sequence = ++refreshSequence.current;
    if (!silent) setLoading(true);
    try {
      const next = await api.getGatewayOverview();
      if (sequence !== refreshSequence.current) return;
      setOverview(next);
      setError(null);
      if (next.running) {
        try {
          const catalog = await api.getGatewayModels();
          const ids = catalog.data.map((model) => model.id);
          setAcpModelIds(ids);
          const fallback = ids.includes(next.defaultModel) ? next.defaultModel : "codebuddy-acp";
          setDefaultModel((current) => ids.includes(current) ? current : fallback);
          setChatModel((current) => ids.includes(current) ? current : fallback);
        } catch {
          // 网关刚启动或 CLI 模型目录尚未就绪时，沿用内置列表并在下次轮询重试。
        }
      }
      setDefaultModel((current) => current || next.defaultModel);
      setChatModel((current) => current || next.defaultModel);
    } catch (cause) {
      if (sequence === refreshSequence.current) setError(api.asError(cause));
    } finally {
      if (sequence === refreshSequence.current) setLoading(false);
    }
  }

  useEffect(() => {
    void refresh();
    // 只随面板切换重新拉一次日志；轮询由下面的定时器统一负责。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [panel]);

  useEffect(() => {
    const timer = window.setInterval(() => {
      void refresh(true);
    }, 5000);
    return () => window.clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    let cancelled = false;
    const refreshCliStatus = async () => {
      try {
        const next = await api.getRotateStatus();
        if (!cancelled) setRotateStatus(next);
      } catch {
        // 网关状态照常使用；CLI 账号状态下次轮询时重试。
      }
    };
    void refreshCliStatus();
    const timer = window.setInterval(() => void refreshCliStatus(), 15_000);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, []);

  async function onToggleEnabled(enabled: boolean) {
    setBusy(true);
    try {
      await api.setGatewayEnabled(enabled);
      toast.success(enabled ? "网关已启动" : "网关已停止");
      await refresh(true);
    } catch (cause) {
      toast.error("切换网关失败", { description: api.asError(cause) });
    } finally {
      setBusy(false);
    }
  }

  async function onSaveConfig() {
    setBusy(true);
    try {
      await api.saveGatewayConfig({ defaultModel });
      toast.success("配置已保存");
      await refresh(true);
    } catch (cause) {
      toast.error("保存失败", { description: api.asError(cause) });
    } finally {
      setBusy(false);
    }
  }

  async function onProbe() {
    if (!overview?.running) {
      toast.error("请先启动网关");
      return;
    }
    const model = defaultModel || overview.defaultModel || "codebuddy-acp";
    const started = performance.now();
    setBusy(true);
    try {
      const response = await fetch(`http://127.0.0.1:${overview.port}/v1/chat/completions`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ model, stream: false, messages: [{ role: "user", content: "只回复 pong" }] }),
      });
      const body = await response.json();
      if (!response.ok) throw new Error(body?.error?.message || `HTTP ${response.status}`);
      const reply = body?.choices?.[0]?.message?.content ?? "请求成功";
      toast.success(`${body.model || model}  ${Math.round(performance.now() - started)} ms`, { description: String(reply).slice(0, 120) });
    } catch (cause) {
      toast.error("探活失败", { description: api.asError(cause) });
    } finally {
      setBusy(false);
    }
  }

  /** 直接打本机网关的 HTTP 端点，验证「客户端视角」的完整链路。 */
  async function onChat() {
    if (!overview) return;
    setChatting(true);
    setChatOutput("");
    const controller = new AbortController();
    abortRef.current = controller;
    const base = `http://127.0.0.1:${overview.port}`;
    try {
      if (protocol === "openai") {
        const response = await fetch(`${base}/v1/chat/completions`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            model: chatModel || overview.defaultModel,
            stream: chatStream,
            messages: [{ role: "user", content: chatInput }],
          }),
          signal: controller.signal,
        });
        if (!response.ok) {
          const text = await response.text();
          throw new Error(`HTTP ${response.status}：${text.slice(0, 300)}`);
        }
        if (!chatStream) {
          const json = await response.json();
          setChatOutput(json?.choices?.[0]?.message?.content ?? JSON.stringify(json, null, 2));
        } else {
          await readSse(response, (event) => {
            if (event === "[DONE]") return;
            try {
              const chunk = JSON.parse(event);
              const delta = chunk?.choices?.[0]?.delta?.content;
              if (typeof delta === "string") setChatOutput((prev) => prev + delta);
            } catch {
              /* 忽略坏行 */
            }
          });
        }
      } else {
        const response = await fetch(`${base}/v1/messages`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            model: chatModel || overview.defaultModel,
            max_tokens: 1024,
            stream: chatStream,
            messages: [{ role: "user", content: chatInput }],
          }),
          signal: controller.signal,
        });
        if (!response.ok) {
          const text = await response.text();
          throw new Error(`HTTP ${response.status}：${text.slice(0, 300)}`);
        }
        if (!chatStream) {
          const json = await response.json();
          const text = (json?.content ?? [])
            .filter((b: { type?: string }) => b.type === "text")
            .map((b: { text?: string }) => b.text ?? "")
            .join("");
          setChatOutput(text || JSON.stringify(json, null, 2));
        } else {
          await readSseNamed(response, (name, data) => {
            if (name === "content_block_delta") {
              try {
                const parsed = JSON.parse(data);
                const text = parsed?.delta?.text;
                if (typeof text === "string") setChatOutput((prev) => prev + text);
              } catch {
                /* 忽略坏行 */
              }
            }
          });
        }
      }
    } catch (cause) {
      if ((cause as Error)?.name !== "AbortError") {
        setChatOutput((prev) => `${prev}${prev ? "\n\n" : ""}请求失败：${api.asError(cause)}`);
      }
    } finally {
      setChatting(false);
      abortRef.current = null;
    }
  }

  function onStopChat() {
    abortRef.current?.abort();
  }

  const live = Boolean(overview?.running);
  const host = overview ? `http://127.0.0.1:${overview.port}` : "";

  const modelOptions = useMemo(() => {
    if (acpModelIds.length) return acpModelIds.map((id) => ({ id, calls: 0, tokens: 0 }));
    const models = new Map((overview?.models ?? []).map((model) => [model.id, model]));
    return [...models.values()];
  }, [overview, acpModelIds]);

  return (
    <div className="mx-auto flex w-full max-w-5xl min-w-0 flex-col gap-6 px-8 pb-12 pt-4">
      <header className="space-y-3">
        <div className="flex flex-wrap items-center gap-3">
          <div className="flex size-10 items-center justify-center rounded-xl bg-foreground/[0.06]">
            <Network className="size-5" />
          </div>
          <div className="min-w-0">
            <h1 className="text-2xl font-semibold tracking-tight">模型网关</h1>
            <p className="text-sm text-muted-foreground">
              通过 CodeBuddy Code CLI 的无界面模式接入 OpenAI 与 Anthropic 客户端；客户端可按请求切换模型，不会启动 CodeBuddy IDE。
            </p>
          </div>
          <div className="ml-auto flex items-center gap-2">
            <Badge variant={live ? "default" : "secondary"} className="gap-1.5">
              <span
                className={cn(
                  "size-1.5 rounded-full",
                  live ? "bg-emerald-400" : "bg-muted-foreground/60",
                )}
              />
              {live ? "运行中" : "已停止"}
            </Badge>
            <Button
              size="sm"
              variant="outline"
              disabled={busy || !overview}
              onClick={() => void onToggleEnabled(!live)}
            >
              {live ? <Square className="size-3.5" /> : <Play className="size-3.5" />}
              {live ? "停止" : "启动"}
            </Button>
            <Button size="sm" variant="ghost" disabled={loading} onClick={() => void refresh()}>
              <RefreshCw className={cn("size-3.5", loading && "animate-spin")} />
              刷新
            </Button>
          </div>
        </div>

        {error ? (
          <Alert variant="destructive">
            <CircleAlert />
            <AlertTitle>无法读取网关状态</AlertTitle>
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        ) : null}

        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-lg border bg-muted/40 px-3 py-2 text-xs">
          <span className="text-muted-foreground">当前 CLI 账号</span>
          <span className="font-medium">
            {rotateStatus?.activeAccountName || (rotateStatus?.cliConfigured ? "未识别" : "未配置")}
          </span>
          <span className="text-muted-foreground">
            自动换号：{rotateStatus ? (rotateStatus.config.enabled ? "已开启" : "未开启") : "读取中"}
          </span>
          {rotateStatus && (
            <span className="text-muted-foreground">
              {rotateStatus.config.strategy === "expiry_then_preferred" ? "临期优先＋指定账号优先" : "仅临期优先"}
              ，定时检查，请求失败时不会即时换号重试
            </span>
          )}
        </div>

        {live && host ? (
          <div className="flex flex-wrap items-center gap-2 rounded-lg border bg-muted/40 px-3 py-2 text-xs">
            <Terminal className="size-3.5 text-muted-foreground" />
            <span className="text-muted-foreground">客户端 Base URL</span>
            <code className="font-mono">{host}</code>
            <Button size="icon" variant="ghost" className="size-6" onClick={() => void copyText(host)}>
              <Copy className="size-3" />
            </Button>
            <span className="text-muted-foreground">· API Key 可留空 · 通过 CodeBuddy CLI headless 执行</span>
          </div>
        ) : null}

        <Tabs value={panel} onValueChange={(value) => setPanel(value as PanelKey)}>
          <TabsList className="w-full justify-start overflow-x-auto">
            {PANELS.map((item) => (
              <TabsTrigger key={item.key} value={item.key}>
                {item.label}
              </TabsTrigger>
            ))}
          </TabsList>
        </Tabs>
      </header>

      {panel === "overview" ? (
        <div className="space-y-5">
          <div className="grid gap-3 md:grid-cols-3">
            <div className="rounded-lg border bg-card/60 px-4 py-3">
              <div className="text-xs text-muted-foreground">CLI 可用模型</div>
              <div className="mt-1 text-xl font-semibold tabular-nums">{acpModelIds.length || "等待网关启动"}</div>
            </div>
            <div className="rounded-lg border bg-card/60 px-4 py-3">
              <div className="text-xs text-muted-foreground">默认模型</div>
              <div className="mt-1 truncate text-sm font-medium">{overview?.defaultModel ?? "—"}</div>
            </div>
            <div className="rounded-lg border bg-card/60 px-4 py-3">
              <div className="text-xs text-muted-foreground">已运行</div>
              <div className="mt-1 text-sm font-medium">{overview ? formatDuration(overview.uptimeMs) : "—"}</div>
            </div>
          </div>

          <Card>
            <CardHeader>
              <CardTitle className="text-base">模型切换</CardTitle>
              <CardDescription>请求的 model 字段优先；不传 model 时使用下方设置的默认模型。</CardDescription>
            </CardHeader>
            <CardContent>
              <p className="text-sm text-muted-foreground">OpenAI 使用请求体的 <code>model</code> 字段；Anthropic 客户端也可在其模型设置中填写 CodeBuddy 公布的模型 ID。模型列表见“模型”标签。</p>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle className="text-base">接入方式</CardTitle>
              <CardDescription>客户端的 Base URL 与下面的完整请求端点不同。未设置网关 API Key 时，客户端的 Key 可留空或填写任意值。</CardDescription>
            </CardHeader>
            <CardContent className="space-y-2 text-sm">
              <div className="space-y-2 rounded-md border bg-muted/30 p-3 text-xs">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-muted-foreground">OpenAI / Responses Base URL（例如 DSH）</span>
                  <code className="font-mono">{host}/v1</code>
                  <Button size="icon" variant="ghost" className="size-6" onClick={() => void copyText(`${host}/v1`)}>
                    <Copy className="size-3" />
                  </Button>
                </div>
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-muted-foreground">Anthropic SDK Base URL（客户端自动追加 /v1/messages）</span>
                  <code className="font-mono">{host}</code>
                  <Button size="icon" variant="ghost" className="size-6" onClick={() => void copyText(host)}>
                    <Copy className="size-3" />
                  </Button>
                </div>
                <p className="text-muted-foreground">若客户端要求完整请求地址，请使用下方对应端点。</p>
              </div>
              {[
                { label: "Anthropic 协议", path: "/v1/messages" },
                { label: "OpenAI 协议", path: "/v1/chat/completions" },
                { label: "OpenAI Responses", path: "/v1/responses" },
                { label: "模型清单", path: "/v1/models" },
                { label: "健康检查", path: "/health" },
              ].map((row) => (
                <div key={row.path} className="flex items-center gap-3">
                  <span className="w-28 shrink-0 text-muted-foreground">{row.label}</span>
                  <code className="min-w-0 flex-1 truncate font-mono text-xs">
                    {row.path === "/v1/models" || row.path === "/health" ? "GET " : "POST "}
                    {host}
                    {row.path}
                  </code>
                  <Button
                    size="icon"
                    variant="ghost"
                    className="size-6"
                    onClick={() => void copyText(`${host}${row.path}`)}
                  >
                    <Copy className="size-3" />
                  </Button>
                </div>
              ))}
            </CardContent>
          </Card>
        </div>
      ) : null}

      {panel === "models" ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-base">模型</CardTitle>
            <CardDescription>从 CodeBuddy Code CLI 读取。可用真实模型 ID，也可使用 auto 或 codebuddy-acp 选择网关默认模型。</CardDescription>
          </CardHeader>
          <CardContent>
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>模型 ID</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {modelOptions.map((model) => (
                  <TableRow key={model.id}>
                    <TableCell className="font-mono text-xs">
                      {model.id}
                      {model.id === overview?.defaultModel ? (
                        <Badge variant="secondary" className="ml-2 text-[10px]">
                          默认
                        </Badge>
                      ) : null}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </CardContent>
        </Card>
      ) : null}

      {panel === "chat" ? (
        <Card>
          <CardHeader>
            <CardTitle className="text-base">对话测试</CardTitle>
            <CardDescription>
              直接请求本机 headless 网关，测试选择模型后的完整响应。
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            <div className="flex flex-wrap items-end gap-3">
              <div className="space-y-1.5">
                <Label>协议</Label>
                <Select value={protocol} onValueChange={(value) => setProtocol(value as "openai" | "anthropic")}>
                  <SelectTrigger className="w-40">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="openai">OpenAI</SelectItem>
                    <SelectItem value="anthropic">Anthropic</SelectItem>
                  </SelectContent>
                </Select>
              </div>
              <div className="space-y-1.5">
                <Label>模型</Label>
                <Select value={chatModel} onValueChange={setChatModel}>
                  <SelectTrigger className="w-56">
                    <SelectValue placeholder="选择模型" />
                  </SelectTrigger>
                  <SelectContent>
                    {modelOptions.map((model) => (
                      <SelectItem key={model.id} value={model.id}>
                        {model.id}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </div>
              <div className="flex items-center gap-2 pb-2">
                <Switch id="gateway-chat-stream" checked={chatStream} onCheckedChange={setChatStream} />
                <Label htmlFor="gateway-chat-stream">流式</Label>
              </div>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="gateway-chat-input">提问</Label>
              <textarea
                id="gateway-chat-input"
                className="min-h-24 w-full resize-y rounded-md border bg-transparent px-3 py-2 text-sm outline-none focus-visible:ring-2 focus-visible:ring-ring/40"
                value={chatInput}
                onChange={(event) => setChatInput(event.target.value)}
              />
            </div>

            <div className="flex items-center gap-2">
              <Button size="sm" disabled={chatting || !live} onClick={() => void onChat()}>
                {chatting ? <Loader2 className="size-3.5 animate-spin" /> : <Send className="size-3.5" />}
                发送
              </Button>
              {chatting ? (
                <Button size="sm" variant="outline" onClick={onStopChat}>
                  <Square className="size-3.5" />
                  停止
                </Button>
              ) : null}
              {!live ? <span className="text-xs text-muted-foreground">网关未运行，请先启动。</span> : null}
            </div>

            <div className="space-y-1.5">
              <Label>回复</Label>
              <pre className="max-h-80 min-h-24 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 text-sm">
                {chatOutput || "（暂无回复）"}
              </pre>
            </div>
          </CardContent>
        </Card>
      ) : null}

      {panel === "settings" ? (
        <div className="space-y-5">
          <Card>
            <CardHeader>
              <CardTitle className="text-base">网关开关</CardTitle>
              <CardDescription>关闭后本机端口停止监听，已有客户端的请求会直接失败。启动依赖本机 Node.js 与 CodeBuddy Code CLI。</CardDescription>
            </CardHeader>
            <CardContent>
              <div className="flex items-center gap-3">
                <Switch
                  checked={live}
                  disabled={busy}
                  onCheckedChange={(value) => void onToggleEnabled(value)}
                />
                <span className="text-sm">{live ? "已启用" : "已停用"}</span>
              </div>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle className="text-base">默认模型</CardTitle>
              <CardDescription>可在每次 API 请求中传入 model 字段，临时使用其他可用模型。</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              <div className="flex flex-wrap items-center gap-3">
                <Label className="w-32 shrink-0">默认模型</Label>
                <Select value={defaultModel} onValueChange={setDefaultModel}>
                  <SelectTrigger className="w-60">
                    <SelectValue placeholder="选择模型" />
                  </SelectTrigger>
                  <SelectContent>
                    {modelOptions.map((model) => (
                      <SelectItem key={model.id} value={model.id}>
                        {model.id}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
                <span className="text-xs text-muted-foreground">客户端请求未传 model 时使用；调用方可按请求覆盖</span>
              </div>

              <div className="flex items-center gap-2 pt-1">
                <Button size="sm" disabled={busy} onClick={() => void onSaveConfig()}>
                  保存
                </Button>
                <Button size="sm" variant="outline" disabled={busy} onClick={() => void onProbe()}>
                  测试默认模型
                </Button>
              </div>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle className="text-base">headless 运行环境</CardTitle>
              <CardDescription>由独立的 CodeBuddy Code CLI 非交互执行（codebuddy -p），不依赖或启动 CodeBuddy IDE。CLI 工具权限仍按本机权限策略处理。</CardDescription>
            </CardHeader>
            <CardContent className="space-y-1 text-sm">
              <div className="flex items-center gap-3">
                <span className="w-24 shrink-0 text-muted-foreground">执行方式</span>
                <code className="min-w-0 flex-1 break-all font-mono text-xs">codebuddy -p</code>
              </div>
              <div className="flex items-center gap-3">
                <span className="w-24 shrink-0 text-muted-foreground">工作区</span>
                <span className="text-xs">默认 ~/.wb-switch/workspace；可用 CODEBUDDY_HEADLESS_WORKSPACE 指定</span>
              </div>
              <div className="flex items-center gap-3">
                <span className="w-24 shrink-0 text-muted-foreground">配置文件</span>
                <code className="font-mono text-xs">~/.wb-switch/gateway-config.json</code>
              </div>
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle className="text-base">调用日志</CardTitle>
              <CardDescription>按月追加保存为 JSONL，便于后续汇总模型、延迟、成功率和真实 usage/cache 用量。</CardDescription>
            </CardHeader>
            <CardContent className="space-y-2 text-sm">
              <div className="flex flex-wrap items-center gap-2">
                <code className="font-mono text-xs">~/.wb-switch/gateway-logs/YYYY-MM.jsonl</code>
                <Button size="sm" variant="outline" onClick={() => void copyText("~/.wb-switch/gateway-logs/")}>
                  <Copy className="size-3.5" />
                  复制目录
                </Button>
              </div>
              <p className="text-xs text-muted-foreground">仅记录时间、协议、模型、状态、耗时、CLI usage/cache、credits 与错误摘要；不保存对话正文、API Key 或请求头。</p>
            </CardContent>
          </Card>
        </div>
      ) : null}
    </div>
  );
}

/** 读取 `data:` 形式的 SSE，逐条交给回调。 */
async function readSse(response: Response, onEvent: (data: string) => void) {
  const reader = response.body?.getReader();
  if (!reader) throw new Error("响应没有 body");
  const decoder = new TextDecoder();
  let buffer = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    let index: number;
    while ((index = buffer.indexOf("\n")) !== -1) {
      const line = buffer.slice(0, index).replace(/\r$/, "");
      buffer = buffer.slice(index + 1);
      if (!line.startsWith("data:")) continue;
      const data = line.slice(5).trim();
      if (data) onEvent(data);
    }
  }
}

/** 读取带 `event:` 行的 SSE（Anthropic 协议）。 */
async function readSseNamed(response: Response, onEvent: (event: string, data: string) => void) {
  const reader = response.body?.getReader();
  if (!reader) throw new Error("响应没有 body");
  const decoder = new TextDecoder();
  let buffer = "";
  let currentEvent = "";
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    let index: number;
    while ((index = buffer.indexOf("\n")) !== -1) {
      const line = buffer.slice(0, index).replace(/\r$/, "");
      buffer = buffer.slice(index + 1);
      if (line.startsWith("event:")) {
        currentEvent = line.slice(6).trim();
      } else if (line.startsWith("data:")) {
        const data = line.slice(5).trim();
        if (data) onEvent(currentEvent, data);
        currentEvent = "";
      }
    }
  }
}
