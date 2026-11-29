#!/usr/bin/env node
/**
 * CodeBuddy 官方模型 ↔ 本地双协议网关
 *
 *   OpenAI 兼容     POST /v1/chat/completions
 *   Anthropic 兼容  POST /v1/messages
 *   模型清单        GET  /v1/models
 *
 * 上游：https://copilot.tencent.com/v2/chat/completions
 *   - 只接受流式（非流式返回 400 code 11101），所以非流式请求由本网关聚合后再返回
 *   - 鉴权用 Bearer <access_token>，token 池来自 ~/.wb-switch/accounts.json
 *   - 额度/鉴权失败时自动换下一个账号重试
 *
 * 零依赖，仅用 Node 内置模块。
 */
import http from 'node:http'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { execFileSync } from 'node:child_process'

const HOME = os.homedir()
const ROOT = path.join(HOME, '.codebuddy-gateway')
const CONFIG_PATH = path.join(ROOT, 'config.json')
const ACCOUNTS_PATH = process.env.WB_SWITCH_ACCOUNTS_FILE || path.join(HOME, '.wb-switch', 'accounts.json')
const ROTATE_STATE = path.join(HOME, '.codebuddy-rotate', 'state.json')
const HELPER = path.join(HOME, '.codebuddy-rotate', 'helper.cjs')

/** 已实测可用的官方模型（2026-11 验证，全部 HTTP 200） */
const KNOWN_MODELS = [
  'hy4', 'hy4-flash', 'hy4-preview', 'hy4-preview-f',
  'step-5-preview', 'space-bunny',
  'deepseek-v4.1-flash', 'deepseek-v4-pro',
  'glm-5.3', 'glm-5.3-flash', 'glm-5.2',
  'kimi-k3.1-pro', 'kimi-k3', 'kimi-k2.8-preview',
  'minimax-m3.1-flash', 'mimo-v2.6-pro',
]

const DEFAULTS = {
  host: '127.0.0.1',
  port: 8327,
  /** 非空时校验客户端传来的 key（x-api-key 或 authorization） */
  key: '',
  /** 认不出来的模型名一律回落到这个 */
  defaultModel: 'deepseek-v4.1-flash',
  models: KNOWN_MODELS,
  /** 显式别名，例如 { "claude-sonnet-4-5": "deepseek-v4.1-flash" } */
  modelMap: {},
  /** reasoning_content 处理：drop 丢弃 | text 并入正文 | thinking 输出 thinking 块 */
  reasoning: 'drop',
  upstream: 'https://copilot.tencent.com/v2/chat/completions',
  upstreamTimeoutMs: 300000,
  /** 这些 HTTP 状态码触发换号重试 */
  rotateStatus: [401, 402, 403, 429, 500, 502, 503, 504],
  /** 业务层额度/风控错误码，同样换号 */
  quotaCodes: [6004, 11103],
  /** 单次请求最多尝试几个账号 */
  maxAttempts: 4,
  /** 上游返回空内容的温度类参数是否需要剔除（部分模型不支持 temperature） */
  dropUnsupportedParams: true,
}

function readJson(file, fallback) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, ''))
  } catch {
    return fallback
  }
}

function loadConfig() {
  const saved = readJson(CONFIG_PATH, {})
  return { ...DEFAULTS, ...(saved && typeof saved === 'object' ? saved : {}) }
}

let CONFIG = loadConfig()

/* ------------------------------------------------------------------ 账号池 */

/** 账号 token 池；access_token 本身不带 "Bearer "，这里统一补齐。 */
function loadPool() {
  const raw = readJson(ACCOUNTS_PATH, null)
  const list = Array.isArray(raw) ? raw : Array.isArray(raw?.accounts) ? raw.accounts : []
  const pool = []
  for (const account of list) {
    const token = typeof account?.access_token === 'string' ? account.access_token.trim() : ''
    if (!token) continue
    pool.push({
      id: String(account.id ?? account.nickname ?? pool.length),
      label: String(account.nickname ?? account.email ?? account.id ?? ''),
      bearer: /^bearer\s/i.test(token) ? token : `Bearer ${token}`,
    })
  }
  // 账号池不可用时退回 helper.cjs（它就是给 CLI 吐 token 的那份）
  if (!pool.length) {
    try {
      const out = execFileSync('node', [HELPER], { encoding: 'utf8', timeout: 15000 }).trim()
      if (out) pool.push({ id: 'helper', label: 'helper.cjs', bearer: out })
    } catch { /* 下面统一报错 */ }
  }
  return pool
}

/** 从 rotate/state.json 找当前激活账号，作为轮换起点。 */
function activeIndex(pool) {
  const state = readJson(ROTATE_STATE, {})
  const activeId = typeof state?.activeAccountId === 'string' ? state.activeAccountId : ''
  if (activeId) {
    const found = pool.findIndex(a => a.id === activeId)
    if (found !== -1) return found
  }
  const legacy = Number.parseInt(state?.active, 10)
  if (Number.isFinite(legacy)) return ((legacy % pool.length) + pool.length) % pool.length
  return 0
}

/** id → 冷却到期时间戳 */
const cooldown = new Map()
const COOLDOWN_MS = 60_000

const STARTED_AT = Date.now()

/** 运行期统计与最近请求日志（供控制台展示）。 */
const stats = {
  requests: 0,
  ok: 0,
  failed: 0,
  promptTokens: 0,
  completionTokens: 0,
  rotated: 0,
  /** 每个账号：成功数、失败数、最近使用时间 */
  perAccount: new Map(),
  /** 每个模型：调用次数、token 合计 */
  perModel: new Map(),
  /** 最近请求日志，环形缓冲 */
  recent: [],
  lastQuota: null,
}

const RECENT_LIMIT = 200
let requestSeq = 0

function accountStat(id) {
  let entry = stats.perAccount.get(id)
  if (!entry) {
    entry = { ok: 0, failed: 0, lastUsed: 0, lastError: '' }
    stats.perAccount.set(id, entry)
  }
  return entry
}

function modelStat(name) {
  let entry = stats.perModel.get(name)
  if (!entry) {
    entry = { calls: 0, promptTokens: 0, completionTokens: 0 }
    stats.perModel.set(name, entry)
  }
  return entry
}

function pushRecent(entry) {
  stats.recent.unshift(entry)
  if (stats.recent.length > RECENT_LIMIT) stats.recent.length = RECENT_LIMIT
}

function candidateOrder(pool) {
  if (!pool.length) return []
  const now = Date.now()
  const start = activeIndex(pool)
  const rotated = pool.map((_, i) => pool[(start + i) % pool.length])
  const ready = rotated.filter(a => (cooldown.get(a.id) ?? 0) <= now)
  return ready.length ? ready : rotated // 全在冷却就硬着头皮轮
}

/* ------------------------------------------------------- Anthropic → OpenAI */

function contentToText(content) {
  if (typeof content === 'string') return content
  if (!Array.isArray(content)) return ''
  return content
    .filter(b => b?.type === 'text' && typeof b.text === 'string')
    .map(b => b.text)
    .join('\n')
}

function anthropicToOpenAI(body) {
  const messages = []

  const system = body.system
  const systemText = Array.isArray(system) ? contentToText(system) : typeof system === 'string' ? system : ''
  if (systemText.trim()) messages.push({ role: 'system', content: systemText })

  for (const message of Array.isArray(body.messages) ? body.messages : []) {
    if (!message || typeof message !== 'object') continue
    const role = message.role
    const content = message.content

    if (typeof content === 'string') {
      messages.push({ role, content })
      continue
    }
    if (!Array.isArray(content)) continue

    if (role === 'assistant') {
      const texts = []
      const toolCalls = []
      for (const block of content) {
        if (block?.type === 'text' && typeof block.text === 'string') texts.push(block.text)
        else if (block?.type === 'tool_use') {
          toolCalls.push({
            id: block.id,
            type: 'function',
            function: { name: block.name, arguments: JSON.stringify(block.input ?? {}) },
          })
        }
        // thinking / redacted_thinking 丢弃：上游不回签名，回传会被拒
      }
      const out = { role: 'assistant', content: texts.join('') }
      if (toolCalls.length) out.tool_calls = toolCalls
      messages.push(out)
      continue
    }

    // user 消息：可能同时含文本、图片和 tool_result
    const parts = []
    for (const block of content) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        parts.push({ type: 'text', text: block.text })
      } else if (block?.type === 'image' && block.source?.data) {
        parts.push({
          type: 'image_url',
          image_url: { url: `data:${block.source.media_type || 'image/png'};base64,${block.source.data}` },
        })
      } else if (block?.type === 'tool_result') {
        // tool 消息必须排在紧随其后的 user 文本之前，所以这里立刻插入
        const raw = block.content
        const text = typeof raw === 'string'
          ? raw
          : Array.isArray(raw)
            ? raw.filter(x => x?.type === 'text').map(x => x.text).join('\n')
            : JSON.stringify(raw ?? '')
        messages.push({ role: 'tool', tool_call_id: block.tool_use_id, content: text })
      }
    }
    if (parts.length) {
      const textOnly = parts.every(p => p.type === 'text')
      messages.push({ role: 'user', content: textOnly ? parts.map(p => p.text).join('') : parts })
    }
  }

  const payload = {
    model: body.model,
    messages,
    stream: true,
    stream_options: { include_usage: true },
    max_tokens: clampMaxTokens(body.max_tokens),
  }

  if (Array.isArray(body.tools) && body.tools.length) {
    payload.tools = body.tools
      .filter(t => t && typeof t.name === 'string')
      .map(t => ({
        type: 'function',
        function: {
          name: t.name,
          description: t.description || '',
          parameters: t.input_schema && typeof t.input_schema === 'object'
            ? t.input_schema
            : { type: 'object', properties: {} },
        },
      }))
    if (payload.tools.length) {
      const choice = body.tool_choice
      if (choice?.type === 'any') payload.tool_choice = 'required'
      else if (choice?.type === 'tool' && choice.name) {
        payload.tool_choice = { type: 'function', function: { name: choice.name } }
      } else if (choice?.type === 'auto') payload.tool_choice = 'auto'
      else if (choice?.type === 'none') payload.tool_choice = 'none'
    }
  }

  if (Array.isArray(body.stop_sequences) && body.stop_sequences.length) {
    payload.stop = body.stop_sequences
  }
  if (typeof body.temperature === 'number') payload.temperature = body.temperature
  if (typeof body.top_p === 'number') payload.top_p = body.top_p

  return payload
}

/**
 * 上游多数模型会先输出 reasoning_content，思考吃掉额度后正文就是空的
 * （finish_reason=length、content=""）。所以设一个下限，避免客户端传小值时
 * 只拿到空回复。上限按上游能力截断。
 */
function clampMaxTokens(value) {
  const FLOOR = 4096
  const CEILING = 32000
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return 8192
  return Math.min(Math.max(Math.trunc(n), FLOOR), CEILING)
}

/* ------------------------------------------------------- 模型名归一化 */

function resolveModel(requested) {
  const name = typeof requested === 'string' ? requested.trim() : ''
  if (!name) return CONFIG.defaultModel
  const map = CONFIG.modelMap || {}
  if (typeof map[name] === 'string' && map[name]) return map[name]

  const bare = name.toLowerCase().replace(/^(codebuddy|tencent|cb|anthropic)\//, '')
  if (CONFIG.models.includes(bare)) return bare
  if (typeof map[bare] === 'string' && map[bare]) return map[bare]
  if (bare === 'auto') return CONFIG.defaultModel

  // 未知的 claude-* / gpt-* 名字按档位粗略映射，剩下的回落到默认
  if (bare.includes('haiku')) return 'hy4-flash'
  if (bare.includes('opus')) return 'deepseek-v4-pro'
  return CONFIG.defaultModel
}

/* ------------------------------------------------------------ 上游调用 */

class UpstreamError extends Error {
  constructor(status, code, message) {
    super(message)
    this.status = status
    this.code = code
  }
}

/** 发一次上游请求，拿回 Response（body 是 SSE 流）。 */
async function fetchUpstream(payload, bearer) {
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), CONFIG.upstreamTimeoutMs)
  try {
    const res = await fetch(CONFIG.upstream, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        authorization: bearer,
        accept: 'text/event-stream',
      },
      body: JSON.stringify(payload),
      signal: controller.signal,
    })
    return res
  } finally {
    // 流由调用方读完再取消，这里只清定时器
    clearTimeout(timer)
  }
}

/** 读上游错误体，尽力取出业务码。 */
async function readError(res) {
  let text = ''
  try {
    text = await res.text()
  } catch { /* 忽略 */ }
  let code = 0
  let msg = text.slice(0, 400)
  try {
    const json = JSON.parse(text)
    code = Number(json.code ?? json.error?.code ?? 0) || 0
    msg = json.msg || json.error?.message || json.displayMsg?.zh || msg
  } catch { /* 非 JSON */ }
  return { code, msg }
}

/**
 * 带换号重试的调用。成功时返回 { res, account }。
 * 失败时抛出 UpstreamError。
 */
async function callWithRotation(payload) {
  const pool = loadPool()
  if (!pool.length) {
    throw new UpstreamError(503, 0, '没有可用账号：~/.wb-switch/accounts.json 里找不到 access_token，且 helper.cjs 也没给出 token')
  }
  const order = candidateOrder(pool).slice(0, Math.max(1, CONFIG.maxAttempts))
  let last = null

  for (const account of order) {
    let res
    try {
      res = await fetchUpstream(payload, account.bearer)
    } catch (err) {
      last = new UpstreamError(502, 0, `连接上游失败：${err?.message || err}`)
      const entry = accountStat(account.id)
      entry.failed += 1
      entry.lastError = last.message
      continue
    }
    if (res.ok) {
      const entry = accountStat(account.id)
      entry.lastUsed = Date.now()
      return { res, account }
    }

    const info = await readError(res)
    const rotate = CONFIG.rotateStatus.includes(res.status) || CONFIG.quotaCodes.includes(info.code)
    last = new UpstreamError(res.status, info.code, info.msg || `上游 HTTP ${res.status}`)
    const entry = accountStat(account.id)
    entry.failed += 1
    entry.lastError = `HTTP ${res.status}${info.code ? ` code=${info.code}` : ''}`
    entry.lastUsed = Date.now()
    if (rotate) {
      stats.rotated += 1
      cooldown.set(account.id, Date.now() + COOLDOWN_MS)
      console.error(`[rotate] 账号 ${account.label || account.id} 冷却 ${COOLDOWN_MS / 1000}s：HTTP ${res.status} code=${info.code}`)
      continue
    }
    throw last // 非额度类错误（例如模型名不存在）换号也没用
  }
  throw last || new UpstreamError(503, 0, '所有账号都不可用')
}

/** 把上游 SSE 拆成 OpenAI chunk 对象序列。 */
async function* readChunks(res) {
  const decoder = new TextDecoder()
  let buffer = ''
  let finished = false
  for await (const part of res.body) {
    buffer += decoder.decode(part, { stream: true })
    let index
    while ((index = buffer.indexOf('\n')) !== -1) {
      const line = buffer.slice(0, index).replace(/\r$/, '')
      buffer = buffer.slice(index + 1)
      if (!line.startsWith('data:')) continue
      const data = line.slice(5).trim()
      if (!data) continue
      if (data === '[DONE]') { finished = true; break }
      try {
        yield JSON.parse(data)
      } catch { /* 跳过坏行 */ }
    }
    if (finished) break
  }
}

/* --------------------------------------------------- Anthropic 流式输出 */

// OpenAI 的 "stop" 是正常说完了，对应 Anthropic 的 end_turn；
// stop_sequence 只在真的命中 stop 串时才用（上游不区分，保守取 end_turn）。
const STOP_MAP = { tool_calls: 'tool_use', function_call: 'tool_use', length: 'max_tokens', stop: 'end_turn', content_filter: 'end_turn' }

/**
 * 把 OpenAI chunk 流转成 Anthropic SSE。
 * 文本与 tool_use 按到达顺序开合内容块。
 */
async function translateToAnthropic(res, model, send) {
  let started = false
  let nextIndex = 0
  let openKind = null      // 'text' | 'tool' | null
  let openIndex = -1
  const tools = new Map()  // 上游 tool index → { blockIndex, id, name }
  let stopReason = null
  let usage = { input_tokens: 0, output_tokens: 0 }
  let messageId = `msg_${Date.now().toString(36)}`

  const startMessage = () => {
    started = true
    send('message_start', {
      type: 'message_start',
      message: {
        id: messageId,
        type: 'message',
        role: 'assistant',
        model,
        content: [],
        stop_reason: null,
        stop_sequence: null,
        usage: { input_tokens: 0, output_tokens: 0 },
      },
    })
  }

  const closeBlock = () => {
    if (openKind === null) return
    send('content_block_stop', { type: 'content_block_stop', index: openIndex })
    openKind = null
    openIndex = -1
  }

  const openText = () => {
    if (openKind === 'text') return
    closeBlock()
    openIndex = nextIndex++
    openKind = 'text'
    send('content_block_start', {
      type: 'content_block_start',
      index: openIndex,
      content_block: { type: 'text', text: '' },
    })
  }

  try {
    for await (const chunk of readChunks(res)) {
      if (!started) {
        if (typeof chunk.id === 'string' && chunk.id) messageId = `msg_${chunk.id}`
        startMessage()
      }
      if (chunk.usage && typeof chunk.usage === 'object') {
        usage.input_tokens = Number(chunk.usage.prompt_tokens ?? chunk.usage.input_tokens ?? usage.input_tokens) || usage.input_tokens
        usage.output_tokens = Number(chunk.usage.completion_tokens ?? chunk.usage.output_tokens ?? usage.output_tokens) || usage.output_tokens
      }

      const choices = Array.isArray(chunk.choices) ? chunk.choices : []
      const choice = choices[0]
      if (!choice) continue
      const delta = choice.delta || {}

      const reasoning = typeof delta.reasoning_content === 'string' ? delta.reasoning_content : ''
      if (reasoning && CONFIG.reasoning === 'text') {
        openText()
        send('content_block_delta', {
          type: 'content_block_delta',
          index: openIndex,
          delta: { type: 'text_delta', text: reasoning },
        })
      } else if (reasoning && CONFIG.reasoning === 'thinking') {
        if (openKind !== 'tool') {
          openText()
          send('content_block_delta', {
            type: 'content_block_delta',
            index: openIndex,
            delta: { type: 'text_delta', text: reasoning },
          })
        }
      }

      const text = typeof delta.content === 'string' ? delta.content : ''
      if (text) {
        openText()
        send('content_block_delta', {
          type: 'content_block_delta',
          index: openIndex,
          delta: { type: 'text_delta', text },
        })
      }

      for (const call of Array.isArray(delta.tool_calls) ? delta.tool_calls : []) {
        const key = Number.isInteger(call.index) ? call.index : 0
        let entry = tools.get(key)
        if (!entry) {
          closeBlock()
          entry = {
            blockIndex: nextIndex++,
            id: typeof call.id === 'string' && call.id ? call.id : `toolu_${Date.now().toString(36)}_${key}`,
            name: call.function?.name || '',
          }
          tools.set(key, entry)
          openKind = 'tool'
          openIndex = entry.blockIndex
          send('content_block_start', {
            type: 'content_block_start',
            index: entry.blockIndex,
            content_block: { type: 'tool_use', id: entry.id, name: entry.name, input: {} },
          })
        } else if (!entry.name && call.function?.name) {
          entry.name = call.function.name
        }
        const fragment = call.function?.arguments
        if (typeof fragment === 'string' && fragment) {
          send('content_block_delta', {
            type: 'content_block_delta',
            index: entry.blockIndex,
            delta: { type: 'input_json_delta', partial_json: fragment },
          })
        }
      }

      if (choice.finish_reason) stopReason = STOP_MAP[choice.finish_reason] || 'end_turn'
    }
  } finally {
    if (!started) startMessage()
    closeBlock()
    send('message_delta', {
      type: 'message_delta',
      delta: { stop_reason: stopReason || (tools.size ? 'tool_use' : 'end_turn'), stop_sequence: null },
      usage,
    })
    send('message_stop', { type: 'message_stop' })
  }
}

/** 聚合 OpenAI 流成一条 Anthropic 非流式消息。 */
async function collectAsAnthropic(res, model) {
  const blocks = []
  const tools = new Map()
  let textBuffer = ''
  let stopReason = null
  const usage = { input_tokens: 0, output_tokens: 0 }

  const flushText = () => {
    if (textBuffer) {
      blocks.push({ type: 'text', text: textBuffer })
      textBuffer = ''
    }
  }

  for await (const chunk of readChunks(res)) {
    if (chunk.usage && typeof chunk.usage === 'object') {
      usage.input_tokens = Number(chunk.usage.prompt_tokens ?? usage.input_tokens) || usage.input_tokens
      usage.output_tokens = Number(chunk.usage.completion_tokens ?? usage.output_tokens) || usage.output_tokens
    }
    const choice = (Array.isArray(chunk.choices) ? chunk.choices : [])[0]
    if (!choice) continue
    const delta = choice.delta || {}
    if (typeof delta.reasoning_content === 'string' && delta.reasoning_content && CONFIG.reasoning === 'text') {
      textBuffer += delta.reasoning_content
    }
    if (typeof delta.content === 'string') textBuffer += delta.content
    for (const call of Array.isArray(delta.tool_calls) ? delta.tool_calls : []) {
      const key = Number.isInteger(call.index) ? call.index : 0
      let entry = tools.get(key)
      if (!entry) {
        entry = {
          id: typeof call.id === 'string' && call.id ? call.id : `toolu_${Date.now().toString(36)}_${key}`,
          name: call.function?.name || '',
          json: '',
        }
        tools.set(key, entry)
      } else if (!entry.name && call.function?.name) {
        entry.name = call.function.name
      }
      if (typeof call.function?.arguments === 'string') entry.json += call.function.arguments
    }
    if (choice.finish_reason) stopReason = STOP_MAP[choice.finish_reason] || 'end_turn'
  }

  flushText()
  for (const entry of [...tools.values()]) {
    let input = {}
    try {
      input = entry.json ? JSON.parse(entry.json) : {}
    } catch {
      input = {}
    }
    blocks.push({ type: 'tool_use', id: entry.id, name: entry.name, input })
  }

  return {
    id: `msg_${Date.now().toString(36)}`,
    type: 'message',
    role: 'assistant',
    model,
    content: blocks.length ? blocks : [{ type: 'text', text: '' }],
    stop_reason: stopReason || (tools.size ? 'tool_use' : 'end_turn'),
    stop_sequence: null,
    usage,
  }
}

/** 聚合 OpenAI 流成一条 OpenAI 非流式响应。 */
async function collectAsOpenAI(res, model) {
  let id = `chatcmpl_${Date.now().toString(36)}`
  let content = ''
  let reasoning = ''
  const tools = new Map()
  let finish = null
  let usage = null

  for await (const chunk of readChunks(res)) {
    if (typeof chunk.id === 'string' && chunk.id) id = chunk.id
    if (chunk.usage && typeof chunk.usage === 'object') usage = chunk.usage
    const choice = (Array.isArray(chunk.choices) ? chunk.choices : [])[0]
    if (!choice) continue
    const delta = choice.delta || {}
    if (typeof delta.content === 'string') content += delta.content
    if (typeof delta.reasoning_content === 'string') reasoning += delta.reasoning_content
    for (const call of Array.isArray(delta.tool_calls) ? delta.tool_calls : []) {
      const key = Number.isInteger(call.index) ? call.index : 0
      let entry = tools.get(key)
      if (!entry) {
        entry = { id: call.id || `call_${key}`, name: '', arguments: '' }
        tools.set(key, entry)
      }
      if (call.function?.name) entry.name += call.function.name
      if (typeof call.function?.arguments === 'string') entry.arguments += call.function.arguments
    }
    if (choice.finish_reason) finish = choice.finish_reason
  }

  const message = { role: 'assistant', content }
  if (CONFIG.reasoning === 'text' && reasoning) message.reasoning_content = reasoning
  if (tools.size) {
    message.tool_calls = [...tools.values()].map((entry, index) => ({
      id: entry.id,
      type: 'function',
      index,
      function: { name: entry.name, arguments: entry.arguments },
    }))
    if (!finish) finish = 'tool_calls'
  }

  return {
    id,
    object: 'chat.completion',
    created: Math.floor(Date.now() / 1000),
    model,
    choices: [{ index: 0, message, finish_reason: finish || 'stop', logprobs: null }],
    usage: usage || { prompt_tokens: 0, completion_tokens: 0, total_tokens: 0 },
  }
}

/* ------------------------------------------------------------- HTTP 层 */

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = []
    let size = 0
    req.on('data', chunk => {
      size += chunk.length
      if (size > 64 * 1024 * 1024) {
        reject(new Error('请求体超过 64 MB'))
        req.destroy()
        return
      }
      chunks.push(chunk)
    })
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8')
      if (!raw.trim()) return resolve({})
      try {
        resolve(JSON.parse(raw))
      } catch (err) {
        reject(new Error(`JSON 解析失败：${err.message}`))
      }
    })
    req.on('error', reject)
  })
}

function sendJson(res, status, body) {
  const payload = JSON.stringify(body)
  res.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'content-length': Buffer.byteLength(payload),
    'access-control-allow-origin': '*',
  })
  res.end(payload)
}

function sseHead(res) {
  res.writeHead(200, {
    'content-type': 'text/event-stream; charset=utf-8',
    'cache-control': 'no-cache, no-transform',
    connection: 'keep-alive',
    'x-accel-buffering': 'no',
    'access-control-allow-origin': '*',
  })
  if (typeof res.flushHeaders === 'function') res.flushHeaders()
}

function anthropicError(res, status, message) {
  sendJson(res, status, {
    type: 'error',
    error: { type: status === 401 ? 'authentication_error' : 'api_error', message },
  })
}

function openaiError(res, status, message) {
  sendJson(res, status, { error: { message, type: 'upstream_error', code: status } })
}

function unauthorized(req) {
  if (!CONFIG.key) return false
  const bearer = (req.headers.authorization || '').replace(/^Bearer\s+/i, '').trim()
  const apiKey = String(req.headers['x-api-key'] || '').trim()
  return bearer !== CONFIG.key && apiKey !== CONFIG.key
}

function wrapUpstreamError(err) {
  if (err instanceof UpstreamError) return { status: err.status >= 400 && err.status < 600 ? err.status : 502, message: err.message }
  return { status: 500, message: err?.message || String(err) }
}

function beginRequest(protocol, model, body, account) {
  const id = ++requestSeq
  const entry = {
    id,
    at: Date.now(),
    protocol,
    model,
    stream: body.stream === true,
    messages: Array.isArray(body.messages) ? body.messages.length : 0,
    account: account?.label || account?.id || '',
    accountId: account?.id || '',
    status: 'running',
    promptTokens: 0,
    completionTokens: 0,
    ms: 0,
    error: '',
  }
  pushRecent(entry)
  stats.requests += 1
  return entry
}

function finishRequest(entry, usage, error) {
  entry.ms = Date.now() - entry.at
  if (usage && typeof usage === 'object') {
    const prompt = Number(usage.prompt_tokens ?? usage.input_tokens ?? 0) || 0
    const completion = Number(usage.completion_tokens ?? usage.output_tokens ?? 0) || 0
    entry.promptTokens = prompt
    entry.completionTokens = completion
    stats.promptTokens += prompt
    stats.completionTokens += completion
    const m = modelStat(entry.model)
    m.promptTokens += prompt
    m.completionTokens += completion
    if (usage.quota) stats.lastQuota = usage.quota
  }
  modelStat(entry.model).calls += 1
  if (error) {
    entry.status = 'error'
    entry.error = error
    stats.failed += 1
  } else {
    entry.status = 'ok'
    stats.ok += 1
    const acc = accountStat(entry.accountId || entry.account)
    if (acc) acc.ok += 1
  }
}

async function handleOpenAI(req, res, body) {
  const model = resolveModel(body.model)
  const payload = {
    model,
    messages: Array.isArray(body.messages) ? body.messages : [],
    stream: true,
    stream_options: { include_usage: true },
    max_tokens: clampMaxTokens(body.max_tokens ?? body.max_completion_tokens),
  }
  if (Array.isArray(body.tools) && body.tools.length) payload.tools = body.tools
  if (body.tool_choice !== undefined) payload.tool_choice = body.tool_choice
  if (Array.isArray(body.stop) && body.stop.length) payload.stop = body.stop
  else if (typeof body.stop === 'string') payload.stop = [body.stop]
  if (typeof body.temperature === 'number') payload.temperature = body.temperature
  if (typeof body.top_p === 'number') payload.top_p = body.top_p
  if (typeof body.response_format === 'object') payload.response_format = body.response_format

  const { res: upstream, account } = await callWithRotation(payload)
  const track = beginRequest('openai', model, body, account)

  if (body.stream !== true) {
    const collected = await collectAsOpenAI(upstream, model)
    finishRequest(track, collected.usage, null)
    sendJson(res, 200, collected)
    return
  }

  sseHead(res)
  let id = `chatcmpl_${Date.now().toString(36)}`
  const created = Math.floor(Date.now() / 1000)
  let lastUsage = null
  try {
    for await (const chunk of readChunks(upstream)) {
      if (typeof chunk.id === 'string' && chunk.id) id = chunk.id
      if (chunk.usage) lastUsage = chunk.usage
      const choice = (Array.isArray(chunk.choices) ? chunk.choices : [])[0]
      const out = {
        id,
        object: 'chat.completion.chunk',
        created,
        model,
        choices: choice
          ? [{
              index: 0,
              delta: {
                ...(choice.delta || {}),
                ...(CONFIG.reasoning === 'drop' ? { reasoning_content: undefined } : {}),
              },
              finish_reason: choice.finish_reason ?? null,
              logprobs: null,
            }]
          : [],
        usage: chunk.usage ?? null,
      }
      res.write(`data: ${JSON.stringify(out)}\n\n`)
    }
    finishRequest(track, lastUsage, null)
  } catch (err) {
    finishRequest(track, lastUsage, err?.message || String(err))
    throw err
  } finally {
    res.write('data: [DONE]\n\n')
    res.end()
  }
}

async function handleAnthropic(req, res, body) {
  const model = resolveModel(body.model)
  const payload = anthropicToOpenAI(body)
  payload.model = model

  if (!payload.messages.length) {
    anthropicError(res, 400, 'messages 不能为空')
    return
  }

  const { res: upstream, account } = await callWithRotation(payload)
  const track = beginRequest('anthropic', model, body, account)

  if (body.stream !== true) {
    const collected = await collectAsAnthropic(upstream, model)
    finishRequest(track, collected.usage, null)
    sendJson(res, 200, collected)
    return
  }

  sseHead(res)
  const send = (event, data) => {
    if (event === 'message_delta' && data?.usage) finishRequest(track, data.usage, null)
    res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`)
  }
  try {
    await translateToAnthropic(upstream, model, send)
  } catch (err) {
    finishRequest(track, null, err?.message || String(err))
    throw err
  } finally {
    if (track.status === 'running') finishRequest(track, null, null)
  }
  res.end()
}

function listModels() {
  const created = Math.floor(Date.now() / 1000)
  return CONFIG.models.map(id => ({
    id,
    object: 'model',
    created,
    owned_by: 'codebuddy',
    display_name: id,
  }))
}

const UI_PATH = path.join(ROOT, 'ui.html')

/** 控制台页面：每次读盘，改 ui.html 刷新即可生效，不用重启网关。 */
function serveUi(res) {
  let html
  try {
    html = fs.readFileSync(UI_PATH, 'utf8')
  } catch (err) {
    res.writeHead(500, { 'content-type': 'text/html; charset=utf-8' })
    res.end(`<pre style="font:14px/1.6 ui-monospace,monospace;padding:24px">控制台页面读取失败：${err.message}\n\n期望路径：${UI_PATH}</pre>`)
    return
  }
  res.writeHead(200, {
    'content-type': 'text/html; charset=utf-8',
    'cache-control': 'no-store',
  })
  res.end(html)
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url || '/', `http://${req.headers.host || `${CONFIG.host}:${CONFIG.port}`}`)
  const route = url.pathname.replace(/\/+$/, '') || '/'

  if (req.method === 'OPTIONS') {
    res.writeHead(204, {
      'access-control-allow-origin': '*',
      'access-control-allow-headers': '*',
      'access-control-allow-methods': 'GET,POST,OPTIONS',
    })
    res.end()
    return
  }

  try {
    /* ------------------------------------------------------- 控制台 API */

    if (req.method === 'GET' && (route === '/ui' || route === '/ui/')) {
      serveUi(res)
      return
    }

    if (req.method === 'GET' && route === '/api/overview') {
      const pool = loadPool()
      const now = Date.now()
      const accounts = pool.map(account => {
        const entry = stats.perAccount.get(account.id)
        const until = cooldown.get(account.id) ?? 0
        return {
          id: account.id,
          label: account.label,
          active: account.id === pool[activeIndex(pool)]?.id,
          cooling: until > now,
          cooldownLeft: Math.max(0, Math.ceil((until - now) / 1000)),
          ok: entry?.ok ?? 0,
          failed: entry?.failed ?? 0,
          lastUsed: entry?.lastUsed ?? 0,
          lastError: entry?.lastError ?? '',
        }
      })
      const models = CONFIG.models.map(id => {
        const entry = stats.perModel.get(id)
        return { id, calls: entry?.calls ?? 0, tokens: (entry?.promptTokens ?? 0) + (entry?.completionTokens ?? 0) }
      })
      sendJson(res, 200, {
        service: 'codebuddy-gateway',
        version: '1.0.0',
        uptimeMs: now - STARTED_AT,
        startedAt: STARTED_AT,
        upstream: CONFIG.upstream,
        host: CONFIG.host,
        port: CONFIG.port,
        authEnabled: Boolean(CONFIG.key),
        defaultModel: CONFIG.defaultModel,
        reasoning: CONFIG.reasoning,
        maxAttempts: CONFIG.maxAttempts,
        stats: {
          requests: stats.requests,
          ok: stats.ok,
          failed: stats.failed,
          rotated: stats.rotated,
          promptTokens: stats.promptTokens,
          completionTokens: stats.completionTokens,
        },
        accounts,
        models,
        quota: stats.lastQuota,
      })
      return
    }

    if (req.method === 'GET' && route === '/api/logs') {
      sendJson(res, 200, { logs: stats.recent.slice(0, 100) })
      return
    }

    if (req.method === 'POST' && route === '/api/config') {
      const body = await readBody(req)
      const next = { ...CONFIG }
      if (typeof body.defaultModel === 'string' && CONFIG.models.includes(body.defaultModel)) {
        next.defaultModel = body.defaultModel
      }
      if (body.reasoning === 'drop' || body.reasoning === 'text') next.reasoning = body.reasoning
      if (Number.isFinite(Number(body.maxAttempts))) {
        next.maxAttempts = Math.min(Math.max(Math.trunc(Number(body.maxAttempts)), 1), CONFIG.models.length || 8)
      }
      try {
        fs.writeFileSync(CONFIG_PATH, `${JSON.stringify(next, null, 2)}\n`)
      } catch (err) {
        sendJson(res, 500, { error: `写配置失败：${err.message}` })
        return
      }
      CONFIG = next
      sendJson(res, 200, { ok: true, config: { defaultModel: CONFIG.defaultModel, reasoning: CONFIG.reasoning, maxAttempts: CONFIG.maxAttempts } })
      return
    }

    if (req.method === 'POST' && route === '/api/probe') {
      const body = await readBody(req)
      const model = CONFIG.models.includes(body.model) ? body.model : CONFIG.defaultModel
      const started = Date.now()
      try {
        const { res: upstream, account } = await callWithRotation({
          model,
          messages: [{ role: 'user', content: 'ping' }],
          stream: true,
          stream_options: { include_usage: true },
          max_tokens: clampMaxTokens(16),
        })
        let text = ''
        let usage = null
        for await (const chunk of readChunks(upstream)) {
          if (chunk.usage) usage = chunk.usage
          const choice = (Array.isArray(chunk.choices) ? chunk.choices : [])[0]
          if (choice?.delta?.content) text += choice.delta.content
        }
        sendJson(res, 200, {
          ok: true,
          model,
          account: account.label || account.id,
          ms: Date.now() - started,
          reply: text.slice(0, 200),
          usage,
        })
      } catch (err) {
        sendJson(res, 200, { ok: false, model, ms: Date.now() - started, error: err?.message || String(err) })
      }
      return
    }

    if (req.method === 'GET' && (route === '/' || route === '/health')) {
      sendJson(res, 200, {
        ok: true,
        service: 'codebuddy-gateway',
        upstream: CONFIG.upstream,
        accounts: loadPool().length,
        defaultModel: CONFIG.defaultModel,
        console: '/ui',
        endpoints: ['/v1/models', '/v1/chat/completions', '/v1/messages', '/v1/messages/count_tokens'],
      })
      return
    }

    if (req.method === 'GET' && route === '/v1/models') {
      if (unauthorized(req)) return openaiError(res, 401, 'invalid api key')
      sendJson(res, 200, { object: 'list', data: listModels() })
      return
    }

    if (req.method === 'GET' && route.startsWith('/v1/models/')) {
      if (unauthorized(req)) return openaiError(res, 401, 'invalid api key')
      const id = decodeURIComponent(route.slice('/v1/models/'.length))
      const found = listModels().find(m => m.id === id)
      if (!found) return openaiError(res, 404, `未知模型 ${id}`)
      sendJson(res, 200, found)
      return
    }

    if (req.method === 'POST' && route === '/v1/messages/count_tokens') {
      if (unauthorized(req)) return anthropicError(res, 401, 'invalid api key')
      const body = await readBody(req)
      // 上游没有对应接口，按 1 token ≈ 3 字符粗估，够 Claude Code 做上下文判断
      let chars = 0
      const walk = node => {
        if (typeof node === 'string') chars += node.length
        else if (Array.isArray(node)) node.forEach(walk)
        else if (node && typeof node === 'object') Object.values(node).forEach(walk)
      }
      walk(body.messages)
      walk(body.system)
      walk(body.tools)
      sendJson(res, 200, { input_tokens: Math.max(1, Math.ceil(chars / 3)) })
      return
    }

    if (req.method === 'POST' && (route === '/v1/messages' || route === '/v1/messages/')) {
      if (unauthorized(req)) return anthropicError(res, 401, 'invalid api key')
      const body = await readBody(req)
      await handleAnthropic(req, res, body)
      return
    }

    if (req.method === 'POST' && (route === '/v1/chat/completions' || route === '/v1/completions')) {
      if (unauthorized(req)) return openaiError(res, 401, 'invalid api key')
      const body = await readBody(req)
      await handleOpenAI(req, res, body)
      return
    }

    if (route.startsWith('/v1/')) return openaiError(res, 404, `未实现的端点 ${route}`)
    sendJson(res, 404, { error: 'not found' })
  } catch (err) {
    const { status, message } = wrapUpstreamError(err)
    console.error(`[error] ${req.method} ${route} → ${status} ${message}`)
    if (res.headersSent) {
      try { res.end() } catch { /* 已断开 */ }
      return
    }
    if (route.startsWith('/v1/messages')) anthropicError(res, status, message)
    else openaiError(res, status, message)
  }
})

server.listen(CONFIG.port, CONFIG.host, () => {
  const pool = loadPool()
  console.log(`codebuddy-gateway 已启动  http://${CONFIG.host}:${CONFIG.port}`)
  console.log(`  上游      ${CONFIG.upstream}`)
  console.log(`  账号池    ${pool.length} 个${pool.length ? `（当前 ${pool[activeIndex(pool)]?.label || ''}）` : ' ← 空！检查 ~/.wb-switch/accounts.json'}`)
  console.log(`  默认模型  ${CONFIG.defaultModel}（共 ${CONFIG.models.length} 个）`)
  console.log(`  OpenAI    POST /v1/chat/completions`)
  console.log(`  Anthropic POST /v1/messages`)
  console.log(`  鉴权      ${CONFIG.key ? '已开启' : '未开启（仅监听回环，建议保持）'}`)
})

for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    console.log(`\n收到 ${signal}，关闭中…`)
    server.close(() => process.exit(0))
    setTimeout(() => process.exit(0), 3000)
  })
}
