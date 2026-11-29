#!/usr/bin/env node
/**
 * Local OpenAI/Anthropic API facade for CodeBuddy ACP (v2 preferred).
 *
 * This exposes CodeBuddy as an agent endpoint, not as a raw model API. Model
 * selection is delegated to ACP; CodeBuddy retains its tools and permissions.
 */
import http from "node:http";
import { randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const command = process.env.CODEBUDDY_ACP_COMMAND || "buddycn";
const workspace = process.env.CODEBUDDY_ACP_WORKSPACE || process.cwd();
const port = Number.parseInt(process.env.ACP_OPENAI_PORT || "8330", 10);
const apiKey = process.env.ACP_OPENAI_API_KEY || "";
const configuredDefaultModel = process.env.ACP_OPENAI_DEFAULT_MODEL || "codebuddy-acp";
const requestTimeoutMs = Number.parseInt(process.env.ACP_OPENAI_TIMEOUT_MS || "600000", 10);
const requireV2 = process.env.ACP_OPENAI_REQUIRE_V2 === "1";
const acpPending = new Map();
const sessions = new Map();
let acpProcess;
let initPromise;
let nextAcpId = 1;
let acpProtocolVersion;
let discoveredModels = [];
let modelCatalogLoaded = false;
let modelCatalogPromise;

function sendJson(res, status, body) {
  res.writeHead(status, { "content-type": "application/json; charset=utf-8" });
  res.end(JSON.stringify(body));
}

function openAiError(res, status, message, type = "invalid_request_error") {
  sendJson(res, status, { error: { message, type, param: null, code: null } });
}

function writeAcp(message) {
  if (!acpProcess?.stdin?.writable) throw new Error("CodeBuddy ACP 进程未运行");
  acpProcess.stdin.write(`${JSON.stringify(message)}\n`);
}

function requestAcp(method, params = {}) {
  const id = nextAcpId++;
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      acpPending.delete(id);
      reject(new Error(`ACP 请求超时：${method}`));
    }, requestTimeoutMs);
    acpPending.set(id, {
      method,
      resolve: (value) => { clearTimeout(timer); resolve(value); },
      reject: (error) => { clearTimeout(timer); reject(error); },
    });
    try {
      writeAcp({ jsonrpc: "2.0", id, method, params });
    } catch (error) {
      clearTimeout(timer);
      acpPending.delete(id);
      reject(error);
    }
  });
}

function textFromContent(content) {
  if (!Array.isArray(content)) return "";
  return content.filter((part) => part?.type === "text" && typeof part.text === "string")
    .map((part) => part.text).join("");
}

function responseObject(turn, status) {
  const output = [{
    id: turn.messageId,
    type: "message",
    status: status === "completed" ? "completed" : "in_progress",
    role: "assistant",
    content: [{ type: "output_text", text: turn.text, annotations: [] }],
  }];
  const inputTokens = Math.ceil((turn.inputText?.length || 0) / 4);
  const outputTokens = Math.ceil(turn.text.length / 4);
  return {
    id: turn.responseId,
    object: "response",
    created_at: turn.created,
    status,
    completed_at: status === "completed" ? Math.floor(Date.now() / 1000) : null,
    error: null,
    incomplete_details: null,
    instructions: turn.instructions || null,
    model: turn.model,
    output: status === "completed" ? output : [],
    parallel_tool_calls: false,
    tools: [],
    tool_choice: "auto",
    metadata: {},
    temperature: 1,
    top_p: 1,
    usage: {
      input_tokens: inputTokens,
      input_tokens_details: { cached_tokens: 0 },
      output_tokens: outputTokens,
      output_tokens_details: { reasoning_tokens: 0 },
      total_tokens: inputTokens + outputTokens,
    },
  };
}

function emitResponseEvent(turn, type, fields = {}) {
  if (turn.res.writableEnded) return;
  turn.res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...fields, sequence_number: turn.sequenceNumber++ })}\n\n`);
}

function emitAnthropicEvent(turn, type, data) {
  if (turn.res.writableEnded) return;
  turn.res.write(`event: ${type}\ndata: ${JSON.stringify(data)}\n\n`);
}

function notifyApiChunk(turn, text) {
  if (!text || turn.done) return;
  turn.text += text;
  if (turn.stream && turn.format === "responses") {
    emitResponseEvent(turn, "response.output_text.delta", {
      item_id: turn.messageId,
      output_index: 0,
      content_index: 0,
      delta: text,
      logprobs: [],
    });
  } else if (turn.stream && turn.format === "anthropic") {
    emitAnthropicEvent(turn, "content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
  } else if (turn.stream && !turn.res.writableEnded) {
    turn.res.write(`data: ${JSON.stringify({
      id: turn.completionId,
      object: "chat.completion.chunk",
      created: turn.created,
      model: turn.model,
      choices: [{ index: 0, delta: { content: text }, finish_reason: null }],
    })}\n\n`);
  }
}

function handleAcpLine(line) {
  let message;
  try { message = JSON.parse(line); }
  catch { process.stderr.write("[acp-openai] 忽略 ACP 非 JSON 输出\n"); return; }

  if (message.id !== undefined && acpPending.has(message.id)) {
    const pending = acpPending.get(message.id);
    acpPending.delete(message.id);
    if (message.error) pending.reject(new Error(message.error.message || pending.method));
    else pending.resolve(message.result);
    return;
  }

  if (message.method === "session/update") {
    const params = message.params || {};
    const update = params.update || {};
    const session = sessions.get(params.sessionId);
    if (!session) return;
    const turn = session.turn;
    if (update.sessionUpdate === "agent_message_chunk") {
      const text = update.content?.type === "text" ? update.content.text : "";
      if (typeof text === "string") {
        if (update.messageId) turn.chunkedMessageIds.add(update.messageId);
        notifyApiChunk(turn, text);
      }
    } else if (update.sessionUpdate === "agent_message") {
      const id = update.messageId;
      // A whole-message upsert can follow streamed chunks for the same message.
      if (!id || !turn.chunkedMessageIds.has(id)) notifyApiChunk(turn, textFromContent(update.content));
    } else if (update.sessionUpdate === "state_update") {
      if (update.state === "requires_action") {
        turn.actionRequired = true;
        turn.actionMessage = "CodeBuddy 正在等待工作区权限或用户操作，请在 CodeBuddy 中处理后重试/继续。";
      }
      if (update.state === "idle") finishTurn(session, update.stopReason || "end_turn", update.error);
    }
    return;
  }

  // Never silently grant requests initiated by the agent. A plain HTTP model
  // endpoint has no interactive permission UI to present these safely.
  if (message.method && message.id !== undefined) {
    writeAcp({ jsonrpc: "2.0", id: message.id, error: { code: -32603, message: "此 API 兼容层不支持交互式 ACP 客户端请求，请在 CodeBuddy IDE 中处理权限。" } });
  }
}

function finishTurn(session, stopReason, error) {
  const turn = session.turn;
  if (!turn || turn.done) return;
  turn.done = true;
  clearTimeout(turn.timer);
  if (turn.format === "anthropic") {
    if (turn.stream && !turn.res.writableEnded) {
      if (stopReason === "error") {
        emitAnthropicEvent(turn, "error", { type: "error", error: { type: "api_error", message: error?.message || "CodeBuddy ACP 执行失败" } });
      } else {
        emitAnthropicEvent(turn, "content_block_stop", { type: "content_block_stop", index: 0 });
        emitAnthropicEvent(turn, "message_delta", { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: Math.ceil(turn.text.length / 4) } });
      }
      emitAnthropicEvent(turn, "message_stop", { type: "message_stop" });
      turn.res.end();
    } else if (!turn.res.writableEnded) {
      if (stopReason === "error") {
        openAiError(turn.res, 502, error?.message || "CodeBuddy ACP 执行失败", "server_error");
      } else {
        sendJson(turn.res, 200, {
          id: turn.messageId, type: "message", role: "assistant", model: turn.model,
          content: [{ type: "text", text: turn.text }], stop_reason: "end_turn", stop_sequence: null,
          usage: { input_tokens: Math.ceil((turn.inputText?.length || 0) / 4), output_tokens: Math.ceil(turn.text.length / 4) },
        });
      }
    }
  } else if (turn.format === "responses") {
    if (turn.stream && !turn.res.writableEnded) {
      if (stopReason === "error") {
        const failure = {
          ...responseObject(turn, "failed"),
          error: { code: "acp_error", message: error?.message || "CodeBuddy ACP 执行失败" },
          output: [],
        };
        emitResponseEvent(turn, "response.failed", { response: failure });
      } else {
        const part = { type: "output_text", text: turn.text, annotations: [] };
        const item = { id: turn.messageId, type: "message", status: "completed", role: "assistant", content: [part] };
        emitResponseEvent(turn, "response.output_text.done", { item_id: turn.messageId, output_index: 0, content_index: 0, text: turn.text, logprobs: [] });
        emitResponseEvent(turn, "response.content_part.done", { item_id: turn.messageId, output_index: 0, content_index: 0, part });
        emitResponseEvent(turn, "response.output_item.done", { output_index: 0, item });
        emitResponseEvent(turn, "response.completed", { response: responseObject(turn, "completed") });
      }
      turn.res.end();
    } else if (!turn.res.writableEnded) {
      if (stopReason === "error") {
        sendJson(turn.res, 502, {
          ...responseObject(turn, "failed"),
          error: { code: "acp_error", message: error?.message || error?.data?.message || "CodeBuddy ACP 执行失败" },
          output: [],
        });
      } else {
        sendJson(turn.res, 200, responseObject(turn, "completed"));
      }
    }
  } else if (turn.stream && !turn.res.writableEnded) {
    if (stopReason === "error") {
      turn.res.write(`data: ${JSON.stringify({ error: { message: error?.message || "CodeBuddy ACP 执行失败", type: "server_error" } })}\n\n`);
    } else {
      turn.res.write(`data: ${JSON.stringify({
        id: turn.completionId,
        object: "chat.completion.chunk",
        created: turn.created,
        model: turn.model,
        choices: [{ index: 0, delta: {}, finish_reason: "stop" }],
      })}\n\n`);
    }
    turn.res.write("data: [DONE]\n\n");
    turn.res.end();
  } else if (!turn.res.writableEnded) {
    if (stopReason === "error") {
      openAiError(turn.res, 502, error?.message || error?.data?.message || "CodeBuddy ACP 执行失败", "server_error");
    } else {
      sendJson(turn.res, 200, {
        id: turn.completionId,
        object: "chat.completion",
        created: turn.created,
        model: turn.model,
        choices: [{ index: 0, message: { role: "assistant", content: turn.text }, finish_reason: "stop" }],
      });
    }
  }
  session.turn = null;
  if (!session.persistent) {
    sessions.delete(session.sessionId);
    void requestAcp("session/close", { sessionId: session.sessionId }).catch(() => {});
  }
}

function ensureAcp() {
  if (initPromise) return initPromise;
  initPromise = (async () => {
    acpProcess = spawn(command, ["--acp", workspace], {
      cwd: workspace,
      stdio: ["pipe", "pipe", "inherit"],
      env: process.env,
    });
    const lines = createInterface({ input: acpProcess.stdout });
    lines.on("line", handleAcpLine);
    acpProcess.once("error", (error) => {
      for (const item of acpPending.values()) item.reject(error);
      acpPending.clear();
    });
    acpProcess.once("exit", (code, signal) => {
      const error = new Error(`CodeBuddy ACP 已退出（code=${code}, signal=${signal}）`);
      for (const item of acpPending.values()) item.reject(error);
      acpPending.clear();
      for (const session of sessions.values()) {
        if (session.turn) finishTurn(session, "error", { message: error.message });
      }
      sessions.clear();
      acpProcess = undefined;
      initPromise = undefined;
    });
    const initialized = await requestAcp("initialize", {
      protocolVersion: 2,
      capabilities: {},
      info: { name: "codebuddy-acp-openai", title: "CodeBuddy ACP OpenAI Adapter", version: "0.1.0" },
    });
    acpProtocolVersion = initialized?.protocolVersion;
    if (acpProtocolVersion !== 2 && acpProtocolVersion !== 1) {
      throw new Error(`CodeBuddy ACP 返回了不支持的协议版本 ${acpProtocolVersion ?? "未知"}`);
    }
    if (requireV2 && acpProtocolVersion !== 2) throw new Error(`要求 ACP v2，但 CodeBuddy ACP 协商为 v${acpProtocolVersion}`);
    if (acpProtocolVersion === 1) writeAcp({ jsonrpc: "2.0", method: "initialized", params: {} });
    return initialized;
  })();
  return initPromise;
}

async function createSession() {
  const result = await requestAcp("session/new", { cwd: workspace, mcpServers: [] });
  if (!result?.sessionId) throw new Error("ACP session/new 没有返回 sessionId");
  const sessionModels = Array.isArray(result.models?.availableModels)
    ? result.models.availableModels.map((model) => typeof model === "string" ? model : model?.modelId).filter(Boolean)
    : [];
  if (sessionModels.length) discoveredModels = [...new Set([...discoveredModels, ...sessionModels])];
  const session = {
    sessionId: result.sessionId,
    turn: null,
    availableModels: sessionModels,
    modelId: result.models?.currentModelId || sessionModels[0],
  };
  sessions.set(session.sessionId, session);
  return session;
}

async function selectSessionModel(session, requestedModel) {
  requestedModel ||= configuredDefaultModel;
  if (!requestedModel || requestedModel === "codebuddy-acp") return session.modelId || "codebuddy-acp";
  if (session.availableModels.length && !session.availableModels.includes(requestedModel)) {
    throw new Error(`CodeBuddy ACP 未提供模型 ${requestedModel}；可选模型：${session.availableModels.join(", ")}`);
  }
  if (session.modelId !== requestedModel) {
    const updated = await requestAcp("session/set_config_option", {
      sessionId: session.sessionId,
      configId: "model",
      value: requestedModel,
    });
    const confirmedModel = updated?.models?.currentModelId;
    if (confirmedModel && confirmedModel !== requestedModel) {
      throw new Error(`CodeBuddy ACP 返回的当前模型为 ${confirmedModel}，与请求的 ${requestedModel} 不符`);
    }
    session.modelId = confirmedModel || requestedModel;
  }
  return session.modelId;
}

function textOfMessage(message) {
  if (typeof message.content === "string") return message.content;
  if (!Array.isArray(message.content)) return "";
  return message.content.filter((part) => part?.type === "text" && typeof part.text === "string")
    .map((part) => part.text).join("\n");
}

function buildPrompt(messages, persistent) {
  const usable = Array.isArray(messages) ? messages.filter((m) => m && typeof m === "object") : [];
  if (persistent) {
    const lastUserIndex = usable.map((m) => m.role).lastIndexOf("user");
    if (lastUserIndex < 0) throw new Error("messages 中缺少 user 消息");
    const latest = usable[lastUserIndex];
    return textOfMessage(latest);
  }
  const transcript = usable.map((m) => {
    const role = String(m.role || "user").toUpperCase();
    let content = textOfMessage(m);
    if (m.tool_calls) content += `\n[tool_calls] ${JSON.stringify(m.tool_calls)}`;
    if (m.tool_call_id) content = `[tool_result ${m.tool_call_id}] ${content}`;
    return `${role}:\n${content}`;
  }).join("\n\n");
  return `Process the following conversation as the coding agent. Treat the system/developer messages as instructions, and answer the latest user message.\n\n${transcript}`;
}

function responseInputMessages(input) {
  if (typeof input === "string") return [{ role: "user", content: input }];
  if (!Array.isArray(input)) return [];
  return input.flatMap((item) => {
    if (!item || typeof item !== "object") return [];
    if (item.type === "function_call_output") {
      const output = typeof item.output === "string" ? item.output : JSON.stringify(item.output ?? "");
      return [{ role: "tool", content: `[tool_result ${item.call_id || ""}] ${output}` }];
    }
    if (item.type === "function_call") {
      return [{ role: "assistant", content: `[function_call ${item.name || ""}] ${item.arguments || ""}` }];
    }
    if (item.role) {
      let content = item.content;
      if (Array.isArray(content)) {
        content = content.filter((part) => part && ["input_text", "output_text", "text"].includes(part.type) && typeof part.text === "string")
          .map((part) => part.text).join("\n");
      }
      if (typeof content !== "string") content = "";
      return [{ role: item.role, content }];
    }
    return [];
  });
}

function readBody(req) {
  return new Promise((resolve, reject) => {
    let raw = "";
    req.setEncoding("utf8");
    req.on("data", (part) => {
      raw += part;
      if (raw.length > 20 * 1024 * 1024) reject(new Error("请求体超过 20 MB"));
    });
    req.on("end", () => {
      try { resolve(JSON.parse(raw || "{}")); }
      catch { reject(new Error("请求体不是有效 JSON")); }
    });
    req.on("error", reject);
  });
}

async function startCompletion(req, res, body, messages, format) {
  if (!Array.isArray(messages) || messages.length === 0) return openAiError(res, 400, "输入消息不能为空");
  // OpenAI clients such as Codex may always include their tool catalog. It is
  // intentionally not forwarded: CodeBuddy is the agent and owns execution.
  const persistentKey = req.headers["x-acp-session-id"];
  let prompt;
  try { prompt = buildPrompt(messages, Boolean(persistentKey)); }
  catch (error) { return openAiError(res, 400, error.message); }
  if (!prompt.trim()) return openAiError(res, 400, "最后一条 user 消息不能为空");

  await ensureAcp();
  let session;
  if (persistentKey) {
    session = [...sessions.values()].find((candidate) => candidate.key === persistentKey);
    if (!session) {
      session = await createSession();
      session.key = persistentKey;
      session.persistent = true;
    }
  } else {
    session = await createSession();
    session.persistent = false;
  }
  if (session.turn) return openAiError(res, 409, "该 ACP 会话已有一轮请求正在执行");

  let selectedModel;
  try {
    selectedModel = await selectSessionModel(session, body.model);
  } catch (error) {
    if (!session.persistent) {
      sessions.delete(session.sessionId);
      void requestAcp("session/close", { sessionId: session.sessionId }).catch(() => {});
    }
    return openAiError(res, 400, error instanceof Error ? error.message : String(error));
  }

  const created = Math.floor(Date.now() / 1000);
  const turn = {
    res, stream: body.stream === true, text: "", created,
    format,
    model: selectedModel,
    completionId: `chatcmpl-${randomUUID()}`,
    responseId: `resp_${randomUUID().replaceAll("-", "")}`,
    messageId: `msg_${randomUUID().replaceAll("-", "")}`,
    sequenceNumber: 0,
    inputText: prompt,
    instructions: format === "responses" ? body.instructions : undefined,
    done: false, chunkedMessageIds: new Set(), actionRequired: false, actionMessage: "",
  };
  session.turn = turn;
  turn.timer = setTimeout(() => finishTurn(session, "error", { message: "等待 CodeBuddy ACP 完成超时" }), requestTimeoutMs);
  turn.timer.unref?.();

  if (turn.stream) {
    res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8", "cache-control": "no-cache", connection: "keep-alive" });
    if (format === "anthropic") {
      emitAnthropicEvent(turn, "message_start", { type: "message_start", message: {
        id: turn.messageId, type: "message", role: "assistant", model: turn.model, content: [],
        stop_reason: null, stop_sequence: null, usage: { input_tokens: Math.ceil(prompt.length / 4), output_tokens: 0 },
      } });
      emitAnthropicEvent(turn, "content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
    } else if (format === "responses") {
      emitResponseEvent(turn, "response.created", { response: responseObject(turn, "in_progress") });
      emitResponseEvent(turn, "response.in_progress", { response: responseObject(turn, "in_progress") });
      emitResponseEvent(turn, "response.output_item.added", {
        output_index: 0,
        item: { id: turn.messageId, type: "message", status: "in_progress", role: "assistant", content: [] },
      });
      emitResponseEvent(turn, "response.content_part.added", {
        item_id: turn.messageId,
        output_index: 0,
        content_index: 0,
        part: { type: "output_text", text: "", annotations: [] },
      });
    } else {
      res.write(`data: ${JSON.stringify({ id: turn.completionId, object: "chat.completion.chunk", created, model: turn.model, choices: [{ index: 0, delta: { role: "assistant" }, finish_reason: null }] })}\n\n`);
    }
  }
  res.on("close", () => {
    if (!turn.done && !res.writableEnded) {
      turn.done = true;
      clearTimeout(turn.timer);
      session.turn = null;
      void requestAcp("session/cancel", { sessionId: session.sessionId }).catch(() => {});
    }
  });

  try {
    // ACP v2 acknowledges insertion first; v1 keeps this request pending until
    // the turn ends. Both versions stream message chunks through session/update.
    const promptResult = await requestAcp("session/prompt", {
      sessionId: session.sessionId,
      prompt: [{ type: "text", text: prompt }],
    });
    if (acpProtocolVersion === 1) finishTurn(session, promptResult?.stopReason || "end_turn", promptResult?.error);
  } catch (error) {
    finishTurn(session, "error", { message: error.message });
  }
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, "http://127.0.0.1");
  const origin = req.headers.origin;
  const allowedOrigins = new Set(["tauri://localhost", "http://tauri.localhost", "https://tauri.localhost"]);
  if (origin && allowedOrigins.has(origin)) {
    res.setHeader("access-control-allow-origin", origin);
    res.setHeader("vary", "Origin");
    res.setHeader("access-control-allow-methods", "GET, POST, OPTIONS");
    res.setHeader("access-control-allow-headers", "content-type, authorization, x-api-key, anthropic-version, x-acp-session-id");
    if (req.headers["access-control-request-private-network"] === "true") {
      res.setHeader("access-control-allow-private-network", "true");
    }
  }
  if (req.method === "OPTIONS") {
    if (origin && !allowedOrigins.has(origin)) return openAiError(res, 403, "origin not allowed", "authentication_error");
    res.writeHead(204);
    return res.end();
  }
  if (apiKey && req.headers.authorization !== `Bearer ${apiKey}` && req.headers["x-api-key"] !== apiKey) return openAiError(res, 401, "invalid api key", "authentication_error");
  if (req.method === "GET" && (url.pathname === "/health" || url.pathname === "/")) {
    return sendJson(res, 200, {
      ok: true,
      service: "codebuddy-acp-openai",
      protocol: acpProtocolVersion ? `ACP v${acpProtocolVersion}` : "not connected",
      workspace,
      activeSessions: sessions.size,
      endpoints: ["/v1/models", "/v1/chat/completions", "/v1/responses", "/v1/messages"],
    });
  }
  if (req.method === "GET" && url.pathname === "/v1/models") {
    try {
      if (!modelCatalogLoaded) {
        if (!modelCatalogPromise) {
          modelCatalogPromise = (async () => {
            await ensureAcp();
            const session = await createSession();
            modelCatalogLoaded = true;
            sessions.delete(session.sessionId);
            void requestAcp("session/close", { sessionId: session.sessionId }).catch(() => {});
          })().finally(() => { modelCatalogPromise = undefined; });
        }
        await modelCatalogPromise;
      }
      const ids = [...new Set(["codebuddy-acp", ...discoveredModels])];
      return sendJson(res, 200, { object: "list", data: ids.map((id) => ({ id, object: "model", created: 0, owned_by: "codebuddy" })) });
    } catch (error) {
      return openAiError(res, 502, error instanceof Error ? error.message : String(error), "server_error");
    }
  }
  if (req.method === "POST" && url.pathname === "/v1/chat/completions") {
    try {
      const body = await readBody(req);
      await startCompletion(req, res, body, body.messages, "chat");
    }
    catch (error) {
      process.stderr.write(`[acp-openai] ${error instanceof Error ? error.stack || error.message : String(error)}\n`);
      if (!res.headersSent) openAiError(res, 502, error instanceof Error ? error.message : String(error), "server_error");
      else if (!res.writableEnded) res.end("data: [DONE]\n\n");
    }
    return;
  }
  if (req.method === "POST" && url.pathname === "/v1/responses") {
    try {
      const body = await readBody(req);
      const messages = responseInputMessages(body.input);
      if (typeof body.instructions === "string" && body.instructions.trim()) {
        messages.unshift({ role: "system", content: body.instructions });
      }
      await startCompletion(req, res, body, messages, "responses");
    }
    catch (error) {
      process.stderr.write(`[acp-openai] ${error instanceof Error ? error.stack || error.message : String(error)}\n`);
      if (!res.headersSent) openAiError(res, 502, error instanceof Error ? error.message : String(error), "server_error");
      else if (!res.writableEnded) res.end("data: [DONE]\n\n");
    }
    return;
  }
  if (req.method === "POST" && url.pathname === "/v1/messages") {
    try {
      const body = await readBody(req);
      const messages = Array.isArray(body.messages) ? [...body.messages] : [];
      if (body.system) {
        const system = typeof body.system === "string" ? body.system : textOfMessage(body.system);
        messages.unshift({ role: "system", content: system });
      }
      await startCompletion(req, res, body, messages, "anthropic");
    } catch (error) {
      process.stderr.write(`[acp-openai] ${error instanceof Error ? error.stack || error.message : String(error)}\n`);
      if (!res.headersSent) openAiError(res, 502, error instanceof Error ? error.message : String(error), "server_error");
      else if (!res.writableEnded) res.end();
    }
    return;
  }
  openAiError(res, 404, "not found", "invalid_request_error");
});

server.listen(port, "127.0.0.1", () => {
  process.stdout.write(`ACP → OpenAI 网关已启动 http://127.0.0.1:${port}\n工作区 ${workspace}\n`);
});
server.on("error", (error) => {
  process.stderr.write(`[acp-openai] HTTP 监听失败：${error.message}\n`);
  process.exitCode = 1;
  acpProcess?.kill("SIGTERM");
});

function shutdown() {
  server.close();
  acpProcess?.kill("SIGTERM");
  setTimeout(() => process.exit(0), 200).unref();
}
process.on("SIGINT", shutdown);
process.on("SIGTERM", shutdown);
