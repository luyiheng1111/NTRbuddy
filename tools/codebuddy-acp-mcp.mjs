#!/usr/bin/env node
/**
 * Minimal MCP stdio bridge for the CodeBuddy IDE ACP remote agent.
 *
 * Configure Codex/Claude Code with this script as an MCP server. The bridge
 * starts `buddycn --acp <workspace>`, creates one ACP session, and exposes a
 * single `codebuddy_task` tool. The CodeBuddy IDE remains the execution host.
 */
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const command = process.env.CODEBUDDY_ACP_COMMAND || "buddycn";
const workspace = process.env.CODEBUDDY_ACP_WORKSPACE || process.cwd();
const pending = new Map();
let nextId = 1;
let child;
let acpReady;
let acpSessionId;
let currentTask = null;
let shuttingDown = false;

function writeMcp(message) {
  process.stdout.write(`${JSON.stringify(message)}\n`);
}

function mcpResult(id, result) {
  writeMcp({ jsonrpc: "2.0", id, result });
}

function mcpError(id, code, message) {
  writeMcp({ jsonrpc: "2.0", id, error: { code, message } });
}

function sendAcp(method, params = {}) {
  if (!child?.stdin?.writable) return Promise.reject(new Error("ACP 子进程未运行"));
  const id = nextId++;
  return new Promise((resolve, reject) => {
    pending.set(id, { resolve, reject, method });
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
  });
}

function startAcp() {
  if (acpReady) return acpReady;
  acpReady = (async () => {
    child = spawn(command, ["--acp", workspace], {
      stdio: ["pipe", "pipe", "inherit"],
      env: process.env,
    });
    const lines = createInterface({ input: child.stdout });
    lines.on("line", (line) => {
      let message;
      try {
        message = JSON.parse(line);
      } catch {
        process.stderr.write(`[codebuddy-acp-mcp] 忽略非 JSON ACP 输出\n`);
        return;
      }

      if (message.id !== undefined && pending.has(message.id)) {
        const call = pending.get(message.id);
        pending.delete(message.id);
        if (message.error) call.reject(new Error(message.error.message || call.method));
        else call.resolve(message.result);
        return;
      }

      if (message.method === "session/update" && message.params?.sessionId === acpSessionId) {
        const update = message.params.update;
        if (update?.sessionUpdate === "agent_message_chunk") {
          const text = update.content?.text;
          if (typeof text === "string") currentTask?.chunks.push(text);
        }
      }
    });
    child.once("error", (error) => {
      for (const call of pending.values()) call.reject(error);
      pending.clear();
    });
    child.once("exit", (code, signal) => {
      const error = new Error(`CodeBuddy ACP 进程结束（code=${code}, signal=${signal}）`);
      for (const call of pending.values()) call.reject(error);
      pending.clear();
      child = undefined;
      acpSessionId = undefined;
      acpReady = undefined;
    });

    await sendAcp("initialize", {
      protocolVersion: 1,
      clientInfo: { name: "codebuddy-acp-mcp", version: "0.1.0" },
      clientCapabilities: {},
    });
    child.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method: "initialized", params: {} })}\n`);
    const session = await sendAcp("session/new", { cwd: workspace, mcpServers: [] });
    if (!session?.sessionId) throw new Error("CodeBuddy ACP 没有返回 sessionId");
    acpSessionId = session.sessionId;
    return session;
  })();
  return acpReady;
}

function flattenText(value) {
  if (Array.isArray(value)) return value.map(flattenText).filter(Boolean).join("\n");
  if (typeof value === "string") return value;
  if (value && typeof value.text === "string") return value.text;
  if (value && Array.isArray(value.content)) return flattenText(value.content);
  return "";
}

async function runCodeBuddyTask(task) {
  await startAcp();
  if (currentTask) throw new Error("已有 CodeBuddy 任务正在执行");
  const active = { chunks: [] };
  currentTask = active;
  try {
    const result = await sendAcp("session/prompt", {
      sessionId: acpSessionId,
      prompt: [{ type: "text", text: task }],
    });
    const text = active.chunks.join("").trim() || flattenText(result?.content);
    return text || `CodeBuddy 已完成本轮（${result?.stopReason || "unknown"}），但 ACP 没有返回文本内容。`;
  } finally {
    currentTask = null;
  }
}

async function handle(message) {
  if (!message || message.jsonrpc !== "2.0") return;
  if (message.method === "notifications/initialized" || message.method === "notifications/cancelled") return;
  if (message.method === "initialize") {
    mcpResult(message.id, {
      protocolVersion: message.params?.protocolVersion || "2025-03-26",
      capabilities: { tools: {} },
      serverInfo: { name: "codebuddy-acp-mcp", version: "0.1.0" },
    });
    return;
  }
  if (message.method === "ping") {
    mcpResult(message.id, {});
    return;
  }
  if (message.method === "tools/list") {
    mcpResult(message.id, {
      tools: [{
        name: "codebuddy_task",
        description: "把任务交给当前工作区对应的 CodeBuddy IDE ACP 会话执行，并返回 CodeBuddy 的回复。CodeBuddy IDE 负责文件、终端和权限交互。",
        inputSchema: {
          type: "object",
          properties: { task: { type: "string", description: "要交给 CodeBuddy 执行的任务" } },
          required: ["task"],
        },
      }],
    });
    return;
  }
  if (message.method === "tools/call") {
    if (message.params?.name !== "codebuddy_task") {
      mcpError(message.id, -32602, "未知工具");
      return;
    }
    const task = message.params.arguments?.task;
    if (typeof task !== "string" || !task.trim()) {
      mcpError(message.id, -32602, "task 不能为空");
      return;
    }
    try {
      const text = await runCodeBuddyTask(task);
      mcpResult(message.id, { content: [{ type: "text", text }], isError: false });
    } catch (error) {
      mcpResult(message.id, {
        content: [{ type: "text", text: error instanceof Error ? error.message : String(error) }],
        isError: true,
      });
    }
    return;
  }
  if (message.id !== undefined) mcpError(message.id, -32601, `不支持的方法：${message.method}`);
}

const input = createInterface({ input: process.stdin });
input.on("line", (line) => {
  try {
    void handle(JSON.parse(line)).catch((error) => {
      process.stderr.write(`[codebuddy-acp-mcp] ${error instanceof Error ? error.message : String(error)}\n`);
    });
  } catch {
    process.stderr.write("[codebuddy-acp-mcp] 收到无效 MCP JSON\n");
  }
});

function shutdown() {
  if (shuttingDown) return;
  shuttingDown = true;
  child?.kill("SIGTERM");
  setTimeout(() => process.exit(0), 100).unref();
}
process.on("SIGINT", shutdown);
process.on("SIGTERM", shutdown);
