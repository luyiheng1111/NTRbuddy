#!/usr/bin/env node
/**
 * codebuddy-ntr 网关 11 项测试矩阵
 *
 * 对照 README §2.2（Node 版已验证的测试矩阵）逐条复测 Rust 版网关。
 * 零依赖，只用 Node 内置模块。
 *
 * 用法：
 *   node tests/gate-matrix.mjs [base_url]
 *   默认 http://127.0.0.1:8327，可用第一个参数改地址（含端口）。
 *
 * 退出码：0 = 全部通过；1 = 有失败项。
 */
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

const BASE = (process.argv[2] || 'http://127.0.0.1:8327').replace(/\/+$/, '')
const DEFAULT_MODEL = 'deepseek-v4.1-flash'

const results = []
let pass = 0
let fail = 0

function record(name, ok, detail) {
  results.push({ name, ok, detail })
  ok ? pass++ : fail++
  console.log(`${ok ? '  ✅' : '  ❌'} ${name}${detail ? ` — ${detail}` : ''}`)
}

function assert(name, condition, detail) {
  record(name, Boolean(condition), detail)
  return Boolean(condition)
}

/* ------------------------------------------------------------------ helpers */

async function get(p) {
  const res = await fetch(BASE + p)
  const text = await res.text()
  let json = null
  try { json = JSON.parse(text) } catch { /* 非 JSON */ }
  return { status: res.status, text, json }
}

async function post(p, body) {
  const res = await fetch(BASE + p, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
  const text = await res.text()
  let json = null
  try { json = JSON.parse(text) } catch { /* 非 JSON */ }
  return { status: res.status, text, json }
}

/** 读取 SSE 流，返回 { events: [{event,data}], texts }。 */
async function sse(p, body, { named = false } = {}) {
  const res = await fetch(BASE + p, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  })
  const events = []
  let text = ''
  if (!res.ok || !res.body) {
    const raw = await res.text().catch(() => '')
    return { status: res.status, events, text, raw }
  }
  const reader = res.body.getReader()
  const decoder = new TextDecoder()
  let buffer = ''
  let currentEvent = ''
  for (;;) {
    const { done, value } = await reader.read()
    if (done) break
    buffer += decoder.decode(value, { stream: true })
    let idx
    while ((idx = buffer.indexOf('\n')) !== -1) {
      const line = buffer.slice(0, idx).replace(/\r$/, '')
      buffer = buffer.slice(idx + 1)
      if (named && line.startsWith('event:')) {
        currentEvent = line.slice(6).trim()
        continue
      }
      if (!line.startsWith('data:')) continue
      const data = line.slice(5).trim()
      if (!data) continue
      if (named) {
        events.push({ event: currentEvent || 'message', data })
        currentEvent = ''
      } else {
        events.push({ event: 'data', data })
      }
      if (data !== '[DONE]') {
        try {
          const parsed = JSON.parse(data)
          if (typeof parsed?.choices?.[0]?.delta?.content === 'string') {
            text += parsed.choices[0].delta.content
          }
          if (typeof parsed?.delta?.text === 'string') text += parsed.delta.text
        } catch { /* 忽略 */ }
      }
    }
  }
  return { status: res.status, events, text }
}

/* ------------------------------------------------------------------- tests */

async function t1_health_models() {
  const h = await get('/health')
  assert('1. /health 返回 200', h.status === 200, `HTTP ${h.status}`)
  assert('1. /health 标记 ok', h.json?.ok === true, JSON.stringify(h.json))

  const m = await get('/v1/models')
  assert('1. /v1/models 返回 200', m.status === 200, `HTTP ${m.status}`)
  const ids = (m.json?.data || []).map((x) => x.id)
  assert('1. /v1/models 恰好 16 个模型', ids.length === 16, `得到 ${ids.length} 个`)
}

async function t2_openai_stream() {
  const r = await sse('/v1/chat/completions', {
    model: DEFAULT_MODEL,
    stream: true,
    messages: [{ role: 'user', content: '用一句话介绍你自己' }],
  })
  assert('2. OpenAI 流式 HTTP 200', r.status === 200, `HTTP ${r.status}`)
  assert('2. OpenAI 流式有 [DONE] 结束符',
    r.events.some((e) => e.data === '[DONE]'),
    `${r.events.length} 条事件`)
  assert('2. OpenAI 流式正文非空', r.text.trim().length > 0,
    `${r.text.trim().length} 字`)
}

async function t3_openai_nonstream() {
  const r = await post('/v1/chat/completions', {
    model: DEFAULT_MODEL,
    stream: false,
    messages: [{ role: 'user', content: '回复两个字：收到' }],
  })
  assert('3. OpenAI 非流式 HTTP 200', r.status === 200, `HTTP ${r.status}`)
  const content = r.json?.choices?.[0]?.message?.content
  assert('3. OpenAI 非流式有正文', typeof content === 'string' && content.length > 0,
    JSON.stringify(content)?.slice(0, 60))
  assert('3. OpenAI 非流式 finish_reason 存在',
    typeof r.json?.choices?.[0]?.finish_reason === 'string',
    r.json?.choices?.[0]?.finish_reason)
}

async function t4_anthropic_stream() {
  const r = await sse('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: true,
    max_tokens: 1024,
    messages: [{ role: 'user', content: '用一句话介绍你自己' }],
  }, { named: true })

  assert('4. Anthropic 流式 HTTP 200', r.status === 200, `HTTP ${r.status}`)
  const names = r.events.map((e) => e.event)
  assert('4. 事件序列以 message_start 开始', names[0] === 'message_start', names[0])
  assert('4. 事件序列以 message_stop 结束', names[names.length - 1] === 'message_stop',
    names[names.length - 1])
  assert('4. 含 content_block_start', names.includes('content_block_start'))
  assert('4. 含 content_block_stop', names.includes('content_block_stop'))
  assert('4. 含 message_delta', names.includes('message_delta'))
  assert('4. 流式正文非空', r.text.trim().length > 0, `${r.text.trim().length} 字`)

  // 收尾必须成对：start 之后要有 stop，且没有悬空的 index
  const starts = r.events.filter((e) => e.event === 'content_block_start').length
  const stops = r.events.filter((e) => e.event === 'content_block_stop').length
  assert('4. content_block start/stop 数量相等', starts === stops && starts > 0,
    `start=${starts} stop=${stops}`)
}

async function t5_anthropic_nonstream() {
  const r = await post('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: false,
    max_tokens: 1024,
    messages: [{ role: 'user', content: '回复两个字：收到' }],
  })
  assert('5. Anthropic 非流式 HTTP 200', r.status === 200, `HTTP ${r.status}`)
  assert('5. stop_reason = end_turn', r.json?.stop_reason === 'end_turn',
    r.json?.stop_reason)
  const text = (r.json?.content || [])
    .filter((b) => b.type === 'text')
    .map((b) => b.text)
    .join('')
  assert('5. Anthropic 非流式有正文', text.trim().length > 0, JSON.stringify(text)?.slice(0, 60))
}

async function t6_tool_call() {
  // Anthropic 协议的 tools 是顶层 { name, description, input_schema }，
  // 不是 OpenAI 的 { type, function: {...} }。
  const tools = [{
    name: 'get_weather',
    description: '查询指定城市的天气',
    input_schema: {
      type: 'object',
      properties: { city: { type: 'string', description: '城市名' } },
      required: ['city'],
    },
  }]

  const r = await post('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: false,
    max_tokens: 2048,
    tools,
    messages: [{ role: 'user', content: '北京今天天气怎么样？调用工具查询' }],
  })

  assert('6. 工具调用 HTTP 200', r.status === 200, `HTTP ${r.status} ${r.text.slice(0, 200)}`)
  const toolUse = (r.json?.content || []).find((b) => b.type === 'tool_use')
  assert('6. 返回 tool_use 块', Boolean(toolUse), JSON.stringify(r.json?.content)?.slice(0, 200))
  assert('6. stop_reason = tool_use', r.json?.stop_reason === 'tool_use', r.json?.stop_reason)
  if (toolUse) {
    assert('6. 工具名正确', toolUse.name === 'get_weather', toolUse.name)
    const city = toolUse.input?.city
    assert('6. 参数含 city 且非空', typeof city === 'string' && city.length > 0,
      JSON.stringify(toolUse.input))
  }
}

async function t7_tool_result_roundtrip() {
  const tools = [{
    name: 'get_weather',
    description: '查询指定城市的天气',
    input_schema: {
      type: 'object',
      properties: { city: { type: 'string' } },
      required: ['city'],
    },
  }]

  // 第一轮：拿到 tool_use
  const first = await post('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: false,
    max_tokens: 2048,
    tools,
    messages: [{ role: 'user', content: '北京今天天气怎么样？调用工具查询' }],
  })
  const toolUse = (first.json?.content || []).find((b) => b.type === 'tool_use')
  if (!assert('7. 第一轮拿到 tool_use', Boolean(toolUse),
    JSON.stringify(first.json?.content)?.slice(0, 160))) return

  // 第二轮：把工具结果回传
  const second = await post('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: false,
    max_tokens: 2048,
    tools,
    messages: [
      { role: 'user', content: '北京今天天气怎么样？调用工具查询' },
      {
        role: 'assistant',
        content: [{ type: 'tool_use', id: toolUse.id, name: toolUse.name, input: toolUse.input }],
      },
      {
        role: 'user',
        content: [{
          type: 'tool_result',
          tool_use_id: toolUse.id,
          content: '晴，气温 5℃，西北风 3 级',
        }],
      },
    ],
  })
  assert('7. 第二轮 HTTP 200', second.status === 200, `HTTP ${second.status} ${second.text.slice(0, 200)}`)
  const text = (second.json?.content || [])
    .filter((b) => b.type === 'text')
    .map((b) => b.text)
    .join('')
  assert('7. 基于工具结果给出文本回答', text.trim().length > 0, JSON.stringify(text)?.slice(0, 120))
}

async function t8_system_message() {
  const r = await post('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: false,
    max_tokens: 1024,
    system: '你是一个只回答「暗号」两个字的机器人，绝不解释。',
    messages: [{ role: 'user', content: '暗号是什么？' }],
  })
  assert('8. system 消息 HTTP 200', r.status === 200, `HTTP ${r.status} ${r.text.slice(0, 160)}`)
  const text = (r.json?.content || [])
    .filter((b) => b.type === 'text')
    .map((b) => b.text)
    .join('')
  assert('8. 回答命中 system 设定', text.includes('暗号'), JSON.stringify(text)?.slice(0, 120))
}

async function t9_long_context() {
  const NEEDLE = '金丝雀-7f3a9c-标记'
  const filler = '上下文填充段落，用于拉长输入长度以验证长上下文检索能力。'.repeat(400)
  const body = `${filler.slice(0, 4200)}\n${NEEDLE}\n${filler.slice(0, 4200)}`

  const r = await post('/v1/messages', {
    model: DEFAULT_MODEL,
    stream: false,
    max_tokens: 1024,
    system: '你只回答被要求的标记本身，不要任何前后缀。',
    messages: [{
      role: 'user',
      content: `下面这段文本中间有一个标记，原样输出它，不要解释：\n${body}`,
    }],
  })
  assert('9. 长上下文 HTTP 200', r.status === 200, `HTTP ${r.status} ${r.text.slice(0, 160)}`)
  const text = (r.json?.content || [])
    .filter((b) => b.type === 'text')
    .map((b) => b.text)
    .join('')
  assert('9. 中间捞针精确命中', text.includes(NEEDLE),
    `输入 ${body.length} 字符，回答 ${JSON.stringify(text)?.slice(0, 100)}`)
}

async function t10_concurrency() {
  const N = 8
  const tasks = Array.from({ length: N }, (_, i) =>
    post('/v1/chat/completions', {
      model: DEFAULT_MODEL,
      stream: false,
      messages: [{ role: 'user', content: `回复数字 ${i + 1}` }],
    }).then((r) => ({ i, r }))
      .catch((e) => ({ i, error: e.message })))
  const out = await Promise.all(tasks)
  const nonEmpty = out.filter(({ r, error }) => {
    if (error) return false
    const c = r?.json?.choices?.[0]?.message?.content
    return typeof c === 'string' && c.trim().length > 0
  })
  assert(`10. ${N} 路并发全部非空`, nonEmpty.length === N,
    `${nonEmpty.length}/${N} 成功${out.find((o) => o.error) ? `，首个错误 ${out.find((o) => o.error).error}` : ''}`)
}

async function t11_model_fallback() {
  const r = await post('/v1/chat/completions', {
    model: 'claude-sonnet-4-5-不存在的模型',
    stream: false,
    messages: [{ role: 'user', content: '回复两个字：收到' }],
  })
  assert('11. 未知模型仍返回 200（回落默认）', r.status === 200, `HTTP ${r.status} ${r.text.slice(0, 160)}`)
  assert('11. 响应模型为默认模型',
    r.json?.model === DEFAULT_MODEL, `model=${r.json?.model}`)
  const content = r.json?.choices?.[0]?.message?.content
  assert('11. 回落后正文非空', typeof content === 'string' && content.length > 0,
    JSON.stringify(content)?.slice(0, 60))
}

async function t12_control_plane() {
  const o = await get('/api/overview')
  assert('附. /api/overview 可读', o.status === 200 && typeof o.json === 'object',
    `HTTP ${o.status}`)

  const l = await get('/api/logs')
  assert('附. /api/logs 可读', l.status === 200 && Array.isArray(l.json?.logs),
    `HTTP ${l.status}`)

  const p = await post('/api/probe', { model: DEFAULT_MODEL })
  assert('附. /api/probe 探活成功', p.status === 200 && p.json?.ok === true,
    p.json?.error || `延迟 ${p.json?.ms} ms`)
}

/* -------------------------------------------------------------------- main */

async function main() {
  console.log(`\ncodebuddy-ntr 网关测试矩阵 — ${BASE}\n`)

  // 账号池前置检查：没有账号时后面的用例会全部失败，先给出明确提示。
  const poolRaw = (() => {
    try {
      const file = path.join(os.homedir(), '.wb-switch', 'accounts.json')
      return JSON.parse(fs.readFileSync(file, 'utf8'))
    } catch { return null }
  })()
  const accounts = Array.isArray(poolRaw) ? poolRaw : (poolRaw?.accounts || [])
  const withToken = accounts.filter((a) => typeof a?.access_token === 'string' && a.access_token.trim())
  console.log(`  账号池：${withToken.length} / ${accounts.length} 个有 access_token\n`)
  if (!withToken.length) {
    console.log('  ⚠️  没有可用账号，用例 2-11 会失败。检查 ~/.wb-switch/accounts.json\n')
  }

  const suites = [
    ['1. /health 与 /v1/models', t1_health_models],
    ['2. OpenAI 流式', t2_openai_stream],
    ['3. OpenAI 非流式', t3_openai_nonstream],
    ['4. Anthropic 流式', t4_anthropic_stream],
    ['5. Anthropic 非流式', t5_anthropic_nonstream],
    ['6. 工具调用', t6_tool_call],
    ['7. 多轮工具结果回传', t7_tool_result_roundtrip],
    ['8. system 消息', t8_system_message],
    ['9. 长上下文捞针', t9_long_context],
    ['10. 8 路并发', t10_concurrency],
    ['11. 未知模型回落', t11_model_fallback],
    ['附. 控制台 API', t12_control_plane],
  ]

  for (const [title, fn] of suites) {
    console.log(`\n▸ ${title}`)
    try {
      await fn()
    } catch (error) {
      record(`${title} 异常`, false, error?.message || String(error))
    }
  }

  console.log(`\n${'─'.repeat(56)}`)
  console.log(`结果：${pass} 通过 / ${fail} 失败 / ${results.length} 项\n`)
  process.exit(fail === 0 ? 0 : 1)
}

main().catch((error) => {
  console.error('测试脚本崩溃：', error)
  process.exit(1)
})
