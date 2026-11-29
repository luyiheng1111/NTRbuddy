#!/usr/bin/env node
/**
 * OpenAI / Anthropic API facade for the official CodeBuddy Code headless CLI.
 * Each API request runs as a non-interactive CLI session in the configured workspace.
 */
import http from "node:http";
import { randomUUID } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import { createInterface } from "node:readline";
import { appendFile, mkdir } from "node:fs/promises";
import os from "node:os";
import path from "node:path";

const command = process.env.CODEBUDDY_HEADLESS_COMMAND || "codebuddy";
const workspace = process.env.CODEBUDDY_HEADLESS_WORKSPACE || process.env.CODEBUDDY_ACP_WORKSPACE || process.cwd();
const port = Number.parseInt(process.env.ACP_OPENAI_PORT || "8330", 10);
const apiKey = process.env.ACP_OPENAI_API_KEY || "";
const defaultModel = process.env.ACP_OPENAI_DEFAULT_MODEL || "deepseek-v4.1-flash";
const permissionMode = process.env.CODEBUDDY_HEADLESS_PERMISSION_MODE || "auto";
const timeoutMs = Number.parseInt(process.env.ACP_OPENAI_TIMEOUT_MS || "600000", 10);
const logDir = process.env.CODEBUDDY_GATEWAY_LOG_DIR || path.join(os.homedir(), ".wb-switch", "gateway-logs");
const contexts = new Map();
let logQueue = Promise.resolve();
const FALLBACK_MODELS = [
  "hy4std", "hy4flash-free", "hy4flash", "deepseek-v4.1-flash", "glm-5.4", "glm-5.3",
  "glm-5.3-flash", "glm-5.2", "space-bunny", "minimax-m3.1-flash", "minimax-m2.7",
  "kimi-k3.1-pro", "kimi-k3-1", "kimi-k2.8-preview", "deepseek-v4-pro", "step-5-preview",
  "mimo-v2.6-pro", "custom-local:gpt-6-luna", "custom-local:gpt-6.2-astra",
  "custom-local:gpt-6.2-sol", "custom-local:gpt-6.1-terra",
];
let modelCatalog = [...FALLBACK_MODELS];
let modelCatalogLoaded = false;
let nextId = 1;

function sendJson(res, status, body) {
  res.writeHead(status, { "content-type": "application/json; charset=utf-8" });
  res.end(JSON.stringify(body));
}

function apiError(res, status, message, type = "invalid_request_error") {
  sendJson(res, status, { error: { message, type, param: null, code: null } });
}

function discoverModels() {
  if (modelCatalogLoaded) return;
  modelCatalogLoaded = true;
  const result = spawnSync(command, ["--help"], {
    cwd: workspace,
    encoding: "utf8",
    timeout: 20_000,
    env: process.env,
    maxBuffer: 2 * 1024 * 1024,
  });
  const output = `${result.stdout || ""}\n${result.stderr || ""}`;
  const match = output.match(/Currently supported:\s*\(([^)]+)\)/i);
  if (match) {
    const models = match[1].split(",").map((name) => name.trim()).filter(Boolean);
    if (models.length) modelCatalog = [...new Set(models)];
  }
}

function textOfContent(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content.filter((part) => part && ["text", "input_text", "output_text"].includes(part.type) && typeof part.text === "string")
    .map((part) => part.text).join("\n");
}

function textOfMessage(message) {
  let text = textOfContent(message?.content);
  if (Array.isArray(message?.tool_calls)) text += `\n[tool_calls] ${JSON.stringify(message.tool_calls)}`;
  if (message?.tool_call_id) text = `[tool_result ${message.tool_call_id}] ${text}`;
  return text;
}

function buildPrompt(messages) {
  const transcript = messages.map((message) => {
    const role = String(message?.role || "user").toUpperCase();
    return `${role}:\n${textOfMessage(message)}`;
  }).join("\n\n");
  return `Process the following conversation as the CodeBuddy coding agent. Treat SYSTEM and DEVELOPER messages as instructions. Answer the latest USER message and use tools only when the request needs them.\n\n${transcript}`;
}

function responseMessages(input) {
  if (typeof input === "string") return [{ role: "user", content: input }];
  if (!Array.isArray(input)) return [];
  return input.flatMap((item) => {
    if (!item || typeof item !== "object") return [];
    if (item.type === "function_call_output") return [{ role: "tool", content: `[tool_result ${item.call_id || ""}] ${textOfContent(item.output)}` }];
    if (item.type === "function_call") return [{ role: "assistant", content: `[function_call ${item.name || ""}] ${item.arguments || ""}` }];
    if (item.role) return [{ role: item.role, content: textOfContent(item.content) }];
    return [];
  });
}

function makeTurn(body, messages, format, res) {
  const requested = typeof body.model === "string" && body.model ? body.model : defaultModel;
  const selectedModel = ["codebuddy-acp", "auto", "codebuddy-default"].includes(requested) ? defaultModel : requested;
  discoverModels();
  if (modelCatalog.length && !modelCatalog.includes(selectedModel)) {
    throw new Error(`CodeBuddy CLI 未提供模型 ${selectedModel}；可选模型：${modelCatalog.join(", ")}`);
  }
  const prompt = buildPrompt(messages);
  if (!prompt.trim()) throw new Error("输入消息不能为空");
  const created = Math.floor(Date.now() / 1000);
  const turn = {
    id: `chatcmpl-${randomUUID()}`,
    responseId: `resp_${randomUUID().replaceAll("-", "")}`,
    messageId: `msg_${randomUUID().replaceAll("-", "")}`,
    created,
    model: selectedModel,
    format,
    res,
    prompt,
    text: "",
    stream: body.stream === true,
    sequence: 0,
    done: false,
    stderr: "",
    child: undefined,
    responseContext: messages,
    startedAtMs: Date.now(),
    cliUsage: null,
    cliCredits: null,
    logged: false,
  };
  return turn;
}

function normalizeUsage(source) {
  if (!source || typeof source !== "object") return null;
  const input = source.input_tokens ?? source.inputTokens;
  const output = source.output_tokens ?? source.outputTokens;
  if (!Number.isFinite(input) && !Number.isFinite(output)) return null;
  const cacheRead = source.cache_read_input_tokens ?? source.cacheReadInputTokens ?? 0;
  const cacheWrite = source.cache_creation_input_tokens ?? source.cacheCreationInputTokens ?? 0;
  return {
    input_tokens: Number.isFinite(input) ? input : 0,
    output_tokens: Number.isFinite(output) ? output : 0,
    cache_read_input_tokens: Number.isFinite(cacheRead) ? cacheRead : 0,
    cache_creation_input_tokens: Number.isFinite(cacheWrite) ? cacheWrite : 0,
  };
}

function recordCliUsage(turn, source, credits) {
  const usage = normalizeUsage(source);
  if (usage) turn.cliUsage = usage;
  if (Number.isFinite(credits)) turn.cliCredits = credits;
}

function appendCallLog(turn, error) {
  if (turn.logged) return;
  turn.logged = true;
  const now = new Date();
  const month = `${now.getFullYear()}-${String(now.getMonth() + 1).padStart(2, "0")}`;
  const endpoint = turn.format === "anthropic" ? "/v1/messages"
    : turn.format === "responses" ? "/v1/responses" : "/v1/chat/completions";
  const record = {
    id: turn.id,
    at: now.toISOString(),
    endpoint,
    protocol: turn.format,
    model: turn.model,
    stream: turn.stream,
    status: error ? "error" : "ok",
    duration_ms: Math.max(0, Date.now() - turn.startedAtMs),
    usage: turn.cliUsage,
    usage_source: turn.cliUsage ? "codebuddy_cli" : "unavailable",
    credits: turn.cliCredits,
    error: error ? String(error.message || error).replace(/Bearer\s+[^\s,;]+/gi, "Bearer [redacted]").slice(0, 2000) : null,
  };
  logQueue = logQueue.then(async () => {
    await mkdir(logDir, { recursive: true });
    await appendFile(path.join(logDir, `${month}.jsonl`), `${JSON.stringify(record)}\n`, { mode: 0o600 });
  }).catch((writeError) => {
    process.stderr.write(`[codebuddy-headless] call log write failed: ${writeError.message}\n`);
  });
}

function responseObject(turn, status = "completed") {
  const output = [{
    id: turn.messageId,
    type: "message",
    status: status === "completed" ? "completed" : "in_progress",
    role: "assistant",
    content: [{ type: "output_text", text: turn.text, annotations: [] }],
  }];
  const inputTokens = turn.cliUsage?.input_tokens ?? Math.ceil(turn.prompt.length / 4);
  const outputTokens = turn.cliUsage?.output_tokens ?? Math.ceil(turn.text.length / 4);
  return {
    id: turn.responseId,
    object: "response",
    created_at: turn.created,
    status,
    completed_at: status === "completed" ? Math.floor(Date.now() / 1000) : null,
    error: null,
    incomplete_details: null,
    instructions: null,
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
      input_tokens_details: { cached_tokens: turn.cliUsage?.cache_read_input_tokens ?? 0 },
      output_tokens: outputTokens,
      output_tokens_details: { reasoning_tokens: 0 },
      total_tokens: inputTokens + outputTokens,
    },
  };
}

function emitEvent(turn, name, data) {
  if (turn.res.writableEnded) return;
  turn.res.write(`event: ${name}\ndata: ${JSON.stringify(data)}\n\n`);
}

function emitResponseEvent(turn, type, fields = {}) {
  emitEvent(turn, type, { type, ...fields, sequence_number: turn.sequence++ });
}

function startStream(turn) {
  if (!turn.stream) return;
  turn.res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8", "cache-control": "no-cache", connection: "keep-alive" });
  if (turn.format === "anthropic") {
    emitEvent(turn, "message_start", { type: "message_start", message: {
      id: turn.messageId, type: "message", role: "assistant", model: turn.model,
      content: [], stop_reason: null, stop_sequence: null,
      usage: {
        input_tokens: turn.cliUsage?.input_tokens ?? Math.ceil(turn.prompt.length / 4),
        output_tokens: 0,
        cache_read_input_tokens: turn.cliUsage?.cache_read_input_tokens ?? 0,
        cache_creation_input_tokens: turn.cliUsage?.cache_creation_input_tokens ?? 0,
      },
    } });
    emitEvent(turn, "content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
  } else if (turn.format === "responses") {
    emitResponseEvent(turn, "response.created", { response: responseObject(turn, "in_progress") });
    emitResponseEvent(turn, "response.in_progress", { response: responseObject(turn, "in_progress") });
    emitResponseEvent(turn, "response.output_item.added", { output_index: 0, item: {
      id: turn.messageId, type: "message", status: "in_progress", role: "assistant", content: [],
    } });
    emitResponseEvent(turn, "response.content_part.added", {
      item_id: turn.messageId, output_index: 0, content_index: 0,
      part: { type: "output_text", text: "", annotations: [] },
    });
  } else {
    turn.res.write(`data: ${JSON.stringify({ id: turn.id, object: "chat.completion.chunk", created: turn.created, model: turn.model, choices: [{ index: 0, delta: { role: "assistant" }, finish_reason: null }] })}\n\n`);
  }
}

function appendText(turn, text) {
  if (!text || turn.done) return;
  turn.text += text;
  if (!turn.stream) return;
  if (turn.format === "anthropic") {
    emitEvent(turn, "content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
  } else if (turn.format === "responses") {
    emitResponseEvent(turn, "response.output_text.delta", { item_id: turn.messageId, output_index: 0, content_index: 0, delta: text, logprobs: [] });
  } else {
    turn.res.write(`data: ${JSON.stringify({ id: turn.id, object: "chat.completion.chunk", created: turn.created, model: turn.model, choices: [{ index: 0, delta: { content: text }, finish_reason: null }] })}\n\n`);
  }
}

function saveResponseContext(turn) {
  if (turn.format !== "responses") return;
  contexts.set(turn.responseId, [...turn.responseContext, { role: "assistant", content: turn.text }]);
  while (contexts.size > 128) contexts.delete(contexts.keys().next().value);
}

function finishTurn(turn, error) {
  if (turn.done) return;
  turn.done = true;
  clearTimeout(turn.timer);
  appendCallLog(turn, error);
  if (!error) saveResponseContext(turn);
  if (turn.stream && !turn.res.writableEnded) {
    if (error) {
      if (turn.format === "anthropic") {
        emitEvent(turn, "error", { type: "error", error: { type: "api_error", message: error.message } });
        emitEvent(turn, "message_stop", { type: "message_stop" });
      } else if (turn.format === "responses") {
        const failed = { ...responseObject(turn, "failed"), error: { code: "cli_error", message: error.message }, output: [] };
        emitResponseEvent(turn, "response.failed", { response: failed });
      } else {
        turn.res.write(`data: ${JSON.stringify({ error: { message: error.message, type: "server_error" } })}\n\n`);
        turn.res.write("data: [DONE]\n\n");
      }
    } else if (turn.format === "anthropic") {
      emitEvent(turn, "content_block_stop", { type: "content_block_stop", index: 0 });
      emitEvent(turn, "message_delta", { type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: {
        output_tokens: turn.cliUsage?.output_tokens ?? Math.ceil(turn.text.length / 4),
        cache_read_input_tokens: turn.cliUsage?.cache_read_input_tokens ?? 0,
        cache_creation_input_tokens: turn.cliUsage?.cache_creation_input_tokens ?? 0,
      } });
      emitEvent(turn, "message_stop", { type: "message_stop" });
    } else if (turn.format === "responses") {
      const part = { type: "output_text", text: turn.text, annotations: [] };
      const item = { id: turn.messageId, type: "message", status: "completed", role: "assistant", content: [part] };
      emitResponseEvent(turn, "response.output_text.done", { item_id: turn.messageId, output_index: 0, content_index: 0, text: turn.text, logprobs: [] });
      emitResponseEvent(turn, "response.content_part.done", { item_id: turn.messageId, output_index: 0, content_index: 0, part });
      emitResponseEvent(turn, "response.output_item.done", { output_index: 0, item });
      emitResponseEvent(turn, "response.completed", { response: responseObject(turn) });
    } else {
      turn.res.write(`data: ${JSON.stringify({ id: turn.id, object: "chat.completion.chunk", created: turn.created, model: turn.model, choices: [{ index: 0, delta: {}, finish_reason: "stop" }] })}\n\n`);
      turn.res.write("data: [DONE]\n\n");
    }
    turn.res.end();
  } else if (!turn.res.writableEnded) {
    if (error) return apiError(turn.res, 502, error.message, "server_error");
    if (turn.format === "anthropic") {
      sendJson(turn.res, 200, {
        id: turn.messageId, type: "message", role: "assistant", model: turn.model,
        content: [{ type: "text", text: turn.text }], stop_reason: "end_turn", stop_sequence: null,
        usage: {
          input_tokens: turn.cliUsage?.input_tokens ?? Math.ceil(turn.prompt.length / 4),
          output_tokens: turn.cliUsage?.output_tokens ?? Math.ceil(turn.text.length / 4),
          cache_read_input_tokens: turn.cliUsage?.cache_read_input_tokens ?? 0,
          cache_creation_input_tokens: turn.cliUsage?.cache_creation_input_tokens ?? 0,
        },
      });
    } else if (turn.format === "responses") {
      sendJson(turn.res, 200, responseObject(turn));
    } else {
      sendJson(turn.res, 200, {
        id: turn.id, object: "chat.completion", created: turn.created, model: turn.model,
        choices: [{ index: 0, message: { role: "assistant", content: turn.text }, finish_reason: "stop" }],
        usage: {
          prompt_tokens: turn.cliUsage?.input_tokens ?? Math.ceil(turn.prompt.length / 4),
          completion_tokens: turn.cliUsage?.output_tokens ?? Math.ceil(turn.text.length / 4),
          total_tokens: (turn.cliUsage?.input_tokens ?? Math.ceil(turn.prompt.length / 4)) + (turn.cliUsage?.output_tokens ?? Math.ceil(turn.text.length / 4)),
          prompt_tokens_details: { cached_tokens: turn.cliUsage?.cache_read_input_tokens ?? 0 },
        },
      });
    }
  }
}

function parseCliLine(turn, line) {
  let event;
  try { event = JSON.parse(line); }
  catch { return; }
  if (event.type === "system" && event.subtype === "init" && typeof event.model === "string") {
    turn.model = event.model;
  }
  if (event.type === "assistant" && Array.isArray(event.message?.content)) {
    const text = event.message.content.filter((part) => part?.type === "text" && typeof part.text === "string")
      .map((part) => part.text).join("");
    appendText(turn, text);
    if (typeof event.message.model === "string") turn.model = event.message.model;
  }
  if (event.type === "system" && event.subtype === "usage_update") {
    const turnUsage = event._meta?.["codebuddy.ai/turnUsage"];
    recordCliUsage(turn, turnUsage?.total?.usage || turnUsage?.delta?.usage, turnUsage?.total?.credits ?? turnUsage?.delta?.credits);
  }
  if (event.type === "result") {
    if (event.is_error || event.subtype !== "success") {
      finishTurn(turn, new Error(event.errors?.join("\n") || event.result || `CodeBuddy CLI 结束状态：${event.subtype || "error"}`));
      return;
    }
    recordCliUsage(turn, event.usage, event._meta?.["codebuddy.ai/turnUsage"]?.total?.credits);
    if (!turn.text && typeof event.result === "string") appendText(turn, event.result);
    finishTurn(turn);
  }
}

function startCli(turn) {
  const args = ["-p", "--output-format", "stream-json", "--input-format", "text", "--no-session-persistence", "--permission-mode", permissionMode];
  if (turn.model) args.push("--model", turn.model);
  const child = spawn(command, args, { cwd: workspace, stdio: ["pipe", "pipe", "pipe"], env: process.env });
  turn.child = child;
  const lines = createInterface({ input: child.stdout });
  lines.on("line", (line) => parseCliLine(turn, line));
  child.stderr.on("data", (data) => {
    if (turn.stderr.length < 12_000) turn.stderr += data.toString().slice(0, 12_000 - turn.stderr.length);
  });
  child.once("error", (error) => finishTurn(turn, new Error(`启动 CodeBuddy CLI 失败：${error.message}`)));
  child.once("close", (code, signal) => {
    if (turn.done) return;
    if (code === 0 && turn.text) finishTurn(turn);
    else finishTurn(turn, new Error(turn.stderr.trim() || `CodeBuddy CLI 退出（code=${code}, signal=${signal}）`));
  });
  turn.timer = setTimeout(() => {
    child.kill("SIGTERM");
    finishTurn(turn, new Error("等待 CodeBuddy CLI 响应超时"));
  }, timeoutMs);
  turn.timer.unref?.();
  turn.res.on("close", () => {
    if (!turn.done && !turn.res.writableEnded) {
      turn.done = true;
      clearTimeout(turn.timer);
      appendCallLog(turn, new Error("客户端中断请求"));
      child.kill("SIGTERM");
    }
  });
  child.stdin.end(turn.prompt);
}

function runCompletion(req, res, body, messages, format) {
  if (!Array.isArray(messages) || messages.length === 0) return apiError(res, 400, "输入消息不能为空");
  const previousId = format === "responses" ? body.previous_response_id : undefined;
  const previous = previousId ? contexts.get(previousId) : [];
  const fullMessages = [...(previous || []), ...messages];
  let turn;
  try { turn = makeTurn(body, fullMessages, format, res); }
  catch (error) { return apiError(res, 400, error instanceof Error ? error.message : String(error)); }
  turn.responseContext = fullMessages;
  startStream(turn);
  startCli(turn);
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

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, "http://127.0.0.1");
  const origin = req.headers.origin;
  const allowedOrigins = new Set(["tauri://localhost", "http://tauri.localhost", "https://tauri.localhost"]);
  if (origin && allowedOrigins.has(origin)) {
    res.setHeader("access-control-allow-origin", origin);
    res.setHeader("vary", "Origin");
    res.setHeader("access-control-allow-methods", "GET, POST, OPTIONS");
    res.setHeader("access-control-allow-headers", "content-type, authorization, x-api-key, anthropic-version, x-acp-session-id");
  }
  if (req.method === "OPTIONS") {
    if (origin && !allowedOrigins.has(origin)) return apiError(res, 403, "origin not allowed", "authentication_error");
    res.writeHead(204);
    return res.end();
  }
  if (apiKey && req.headers.authorization !== `Bearer ${apiKey}` && req.headers["x-api-key"] !== apiKey) {
    return apiError(res, 401, "invalid api key", "authentication_error");
  }
  if (req.method === "GET" && (url.pathname === "/health" || url.pathname === "/")) {
    return sendJson(res, 200, {
      ok: true, service: "codebuddy-headless-openai", backend: "CodeBuddy Code CLI (headless)", workspace,
      permissionMode, endpoints: ["/v1/models", "/v1/chat/completions", "/v1/responses", "/v1/messages", "/messages"],
    });
  }
  if (req.method === "GET" && url.pathname === "/v1/models") {
    discoverModels();
    const ids = [...new Set(["auto", "codebuddy-acp", ...modelCatalog])];
    return sendJson(res, 200, { object: "list", data: ids.map((id) => ({ id, object: "model", created: 0, owned_by: "codebuddy" })) });
  }
  if (req.method === "POST" && url.pathname === "/v1/chat/completions") {
    try {
      const body = await readBody(req);
      runCompletion(req, res, body, body.messages, "chat");
    } catch (error) {
      if (!res.headersSent) apiError(res, 400, error instanceof Error ? error.message : String(error));
    }
    return;
  }
  if (req.method === "POST" && url.pathname === "/v1/responses") {
    try {
      const body = await readBody(req);
      const messages = responseMessages(body.input);
      if (typeof body.instructions === "string" && body.instructions.trim()) messages.unshift({ role: "system", content: body.instructions });
      runCompletion(req, res, body, messages, "responses");
    } catch (error) {
      if (!res.headersSent) apiError(res, 400, error instanceof Error ? error.message : String(error));
    }
    return;
  }
  if (req.method === "POST" && ["/v1/messages", "/messages"].includes(url.pathname)) {
    try {
      const body = await readBody(req);
      const messages = Array.isArray(body.messages) ? [...body.messages] : [];
      if (body.system) messages.unshift({ role: "system", content: body.system });
      runCompletion(req, res, body, messages, "anthropic");
    } catch (error) {
      if (!res.headersSent) apiError(res, 400, error instanceof Error ? error.message : String(error));
    }
    return;
  }
  apiError(res, 404, "not found");
});

server.listen(port, "127.0.0.1", () => {
  process.stdout.write(`CodeBuddy headless API gateway listening at http://127.0.0.1:${port}\nWorkspace ${workspace}\n`);
});
server.on("error", (error) => {
  process.stderr.write(`[codebuddy-headless] HTTP listen failed: ${error.message}\n`);
  process.exitCode = 1;
});

function shutdown() {
  server.close();
  setTimeout(() => process.exit(0), 200).unref();
}
process.on("SIGINT", shutdown);
process.on("SIGTERM", shutdown);
