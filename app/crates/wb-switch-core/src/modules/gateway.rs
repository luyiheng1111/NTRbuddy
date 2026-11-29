//! CodeBuddy 官方模型双协议网关（OpenAI / Anthropic 兼容）。
//!
//! 逻辑对齐参考实现 `codebuddy-gateway/server.mjs`：
//! - 账号池轮换：遇到 401/402/403/429/5xx 或额度业务码（6004/11103）自动换号，
//!   失败账号冷却 60 秒，单请求最多尝试 `max_attempts` 次；
//! - 上游 `https://copilot.tencent.com/v2/chat/completions` **只支持流式**，
//!   网关对 `stream:false` 的客户端在内部走流式再聚合；
//! - 工具调用 SSE 是真实增量，需要按 `index` 累加拼接；
//! - 上游会发 `reasoning_content` delta，按配置丢弃 / 并入正文。
//!
//! 该模块不依赖 Tauri：桌面端（`src-tauri`）与 `wb-switch-server` 都能直接挂载
//! [`router`]，复用同一份协议翻译与轮换逻辑。

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::modules::account;
use crate::modules::config;

/// 已实测可用的官方模型（2026-11 验证，全部 HTTP 200）。
pub const KNOWN_MODELS: [&str; 16] = [
    "hy4",
    "hy4-flash",
    "hy4-preview",
    "hy4-preview-f",
    "step-5-preview",
    "space-bunny",
    "deepseek-v4.1-flash",
    "deepseek-v4-pro",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "kimi-k3.1-pro",
    "kimi-k3",
    "kimi-k2.8-preview",
    "minimax-m3.1-flash",
    "mimo-v2.6-pro",
];

/// 失败账号冷却时长。
const COOLDOWN_MS: i64 = 60_000;
/// 请求日志环形缓冲上限。
const RECENT_LIMIT: usize = 200;
/// 请求体上限 64 MB。
const MAX_BODY: usize = 64 * 1024 * 1024;

/// 网关配置文件（默认落在 `~/.wb-switch/gateway-config.json`）。
pub fn config_path() -> std::path::PathBuf {
    config::store_dir().join("gateway-config.json")
}

/// 网关运行期配置。字段与 Node 版 `DEFAULTS` 一一对应。
///
/// Node 版 `config.json` 的 camelCase 键名由 [`normalize_saved_keys`] 在读取时
/// 归一化，不在这里挂 `alias`：alias 会让同一字段在合并后出现两种拼写，
/// 反序列化直接报 duplicate field。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub host: String,
    pub port: u16,
    /// 非空时校验客户端传来的 key（x-api-key 或 authorization）。
    pub key: String,
    /// 认不出来的模型名一律回落到这个。
    pub default_model: String,
    /// 缺省时用 [`KNOWN_MODELS`]：配置文件只写想改的字段也必须能读。
    #[serde(default)]
    pub models: Vec<String>,
    /// 显式别名，例如 { "claude-sonnet-4-5": "deepseek-v4.1-flash" }。
    #[serde(default)]
    pub model_map: Map<String, Value>,
    /// reasoning_content 处理：drop 丢弃 | text 并入正文。
    pub reasoning: String,
    /// 没有 wb-switch 账号可用时，尝试 node <helper> 执行 Node 版 token helper。
    #[serde(default = "default_true")]
    pub helper_fallback: bool,
    pub upstream: String,
    pub upstream_timeout_ms: u64,
    /// 这些 HTTP 状态码触发换号重试。
    pub rotate_status: Vec<u16>,
    /// 业务层额度/风控错误码，同样换号。
    pub quota_codes: Vec<i64>,
    /// 单次请求最多尝试几个账号。
    pub max_attempts: usize,
    /// 网关开关（桌面端用）。
    #[serde(default = "default_false")]
    pub enabled: bool,
}

/// Node 版 `config.json` 的 camelCase 键 → 本结构的 snake_case 键。
///
/// 只映射确实存在的字段；其余键原样保留（serde 默认忽略未知字段）。
const KEY_ALIASES: [(&str, &str); 7] = [
    ("defaultModel", "default_model"),
    ("modelMap", "model_map"),
    ("helperFallback", "helper_fallback"),
    ("upstreamTimeoutMs", "upstream_timeout_ms"),
    ("rotateStatus", "rotate_status"),
    ("quotaCodes", "quota_codes"),
    ("maxAttempts", "max_attempts"),
];

/// 把已保存配置里的 camelCase 键改写成 snake_case。
///
/// 两种拼写同时出现时以 snake_case 为准（写进配置的本就是本工具自己序列化的
/// snake_case，camelCase 是外部拷来的旧文件）。
fn normalize_saved_keys(saved: &mut Value) {
    let Value::Object(map) = saved else {
        return;
    };
    for (camel, snake) in KEY_ALIASES {
        if let Some(value) = map.remove(camel) {
            if !map.contains_key(snake) {
                map.insert(snake.to_string(), value);
            }
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8327,
            key: String::new(),
            default_model: "deepseek-v4.1-flash".to_string(),
            models: KNOWN_MODELS.iter().map(|m| m.to_string()).collect(),
            model_map: Map::new(),
            reasoning: "drop".to_string(),
            helper_fallback: true,
            upstream: "https://copilot.tencent.com/v2/chat/completions".to_string(),
            upstream_timeout_ms: 300_000,
            rotate_status: vec![401, 402, 403, 429, 500, 502, 503, 504],
            quota_codes: vec![6004, 11103],
            max_attempts: 4,
            enabled: false,
        }
    }
}

fn read_json_file(path: &std::path::Path, fallback: Value) -> Value {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text.trim_start_matches('\u{feff}').to_string())
            .unwrap_or(fallback),
        Err(_) => fallback,
    }
}

/// 把 `patch` 覆盖合并进 `base`（对象逐层合并，数组与标量整体替换）。
///
/// 对齐 Node 版 `{ ...DEFAULTS, ...saved }` 的语义：配置文件只写想改的字段，
/// 缺的字段继续用默认值。**不能**改成"整份反序列化失败就全用默认"——那样用户
/// 写了 `{ "port": 9000 }` 会静默丢掉端口，排查起来很痛苦。
fn merge_json(base: &mut Value, patch: &Value) {
    match (base, patch) {
        (Value::Object(base_map), Value::Object(patch_map)) => {
            for (key, value) in patch_map {
                match base_map.get_mut(key) {
                    Some(existing) => merge_json(existing, value),
                    None => {
                        base_map.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base_slot, patch_value) => {
            *base_slot = patch_value.clone();
        }
    }
}

/// 从磁盘读取配置；缺失或损坏时用默认值。
///
/// 已保存的字段覆盖默认值，未保存的字段保持默认——部分配置文件合法。
pub fn load_config() -> GatewayConfig {
    let mut merged = serde_json::to_value(GatewayConfig::default()).unwrap_or(Value::Null);
    let mut saved = read_json_file(&config_path(), Value::Null);
    if saved.is_object() {
        normalize_saved_keys(&mut saved);
        merge_json(&mut merged, &saved);
    }
    serde_json::from_value::<GatewayConfig>(merged).unwrap_or_default()
}

/// 持久化配置。
pub fn save_config(cfg: &GatewayConfig) -> std::io::Result<()> {
    if let Some(parent) = config_path().parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(config_path(), serde_json::to_string_pretty(cfg).unwrap_or_default())
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 生成短 ID 用的 36 进制字符串（对齐 Node 版 `Date.now().toString(36)`）。
fn base36(mut value: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_else(|_| "0".to_string())
}

/// 单调递增的时间戳短 ID。
fn short_id() -> String {
    base36(now_ms().max(0) as u64)
}

/* ------------------------------------------------------------------ 账号池 */

/// 账号池中的一个可用凭据。
#[derive(Debug, Clone)]
pub struct PoolAccount {
    pub id: String,
    pub label: String,
    /// 已补齐 `Bearer ` 前缀的鉴权头值。
    pub bearer: String,
}

/// 读取账号池。`access_token` 本身不带 `Bearer `，这里统一补齐。
pub fn load_pool() -> Vec<PoolAccount> {
    let list = account::load_accounts();
    let accounts = match list.as_slice() {
        [Value::Object(map)] if map.get("accounts").and_then(Value::as_array).is_some() => {
            map.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default()
        }
        _ => list,
    };
    load_pool_from_accounts(&accounts)
}

fn load_pool_from_accounts(list: &[Value]) -> Vec<PoolAccount> {
    let mut pool = Vec::new();
    for (index, acc) in list.iter().enumerate() {
        let token = acc
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if token.is_empty() {
            continue;
        }
        let id = acc
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| acc.get("nickname").and_then(Value::as_str))
            .unwrap_or(&index.to_string())
            .to_string();
        let label = acc
            .get("nickname")
            .and_then(Value::as_str)
            .or_else(|| acc.get("email").and_then(Value::as_str))
            .or_else(|| acc.get("id").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let bearer = if token.to_lowercase().starts_with("bearer ") {
            token
        } else {
            format!("Bearer {token}")
        };
        pool.push(PoolAccount { id, label, bearer });
    }
    pool
}

/// 仅当主账号池为空且配置允许时退回 CodeBuddy CLI 的 token helper。
fn helper_pool(enabled: bool) -> Vec<PoolAccount> {
    if !enabled {
        return Vec::new();
    }
    let helper = config::home_dir()
        .join(".codebuddy-rotate")
        .join("helper.cjs");
    if !helper.is_file() {
        return Vec::new();
    }
    let output = std::process::Command::new("node")
        .arg(helper)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if token.is_empty() || token.contains('\n') || token.contains('\r') {
        return Vec::new();
    }
    let bearer = if token.to_ascii_lowercase().starts_with("bearer ") {
        token
    } else {
        format!("Bearer {token}")
    };
    vec![PoolAccount {
        id: "helper".to_string(),
        label: "helper.cjs".to_string(),
        bearer,
    }]
}

fn load_pool_with_helper(enabled: bool) -> Vec<PoolAccount> {
    let pool = load_pool();
    if pool.is_empty() {
        helper_pool(enabled)
    } else {
        pool
    }
}

fn rotate_state_path() -> std::path::PathBuf {
    config::home_dir().join(".codebuddy-rotate").join("state.json")
}

/// 从 `~/.codebuddy-rotate/state.json` 找当前激活账号，作为轮换起点。
pub fn active_index(pool: &[PoolAccount]) -> usize {
    if pool.is_empty() {
        return 0;
    }
    if let Ok(text) = std::fs::read_to_string(rotate_state_path()) {
        if let Ok(state) = serde_json::from_str::<Value>(&text) {
            if let Some(id) = state.get("activeAccountId").and_then(Value::as_str) {
                if let Some(found) = pool.iter().position(|a| a.id == id) {
                    return found;
                }
            }
            if let Some(legacy) = state.get("active").and_then(Value::as_i64) {
                return ((legacy % pool.len() as i64) + pool.len() as i64) as usize % pool.len();
            }
        }
    }
    0
}

/* ------------------------------------------------------------------ 统计 */

#[derive(Debug, Clone, Default, Serialize)]
pub struct AccountStat {
    pub ok: u64,
    pub failed: u64,
    pub last_used: i64,
    pub last_error: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ModelStat {
    pub calls: u64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub at: i64,
    pub protocol: String,
    pub model: String,
    pub stream: bool,
    pub messages: usize,
    pub account: String,
    pub account_id: String,
    pub status: String,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub ms: i64,
    pub error: String,
}

#[derive(Debug, Default, Serialize)]
pub struct Stats {
    pub requests: u64,
    pub ok: u64,
    pub failed: u64,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub rotated: u64,
    pub per_account: HashMap<String, AccountStat>,
    pub per_model: HashMap<String, ModelStat>,
    pub recent: Vec<LogEntry>,
    pub last_quota: Option<Value>,
}

impl Stats {
    fn account_stat(&mut self, id: &str) -> &mut AccountStat {
        self.per_account
            .entry(id.to_string())
            .or_insert_with(AccountStat::default)
    }
    fn model_stat(&mut self, name: &str) -> &mut ModelStat {
        self.per_model
            .entry(name.to_string())
            .or_insert_with(ModelStat::default)
    }
    fn push_recent(&mut self, entry: LogEntry) {
        self.recent.insert(0, entry);
        if self.recent.len() > RECENT_LIMIT {
            self.recent.truncate(RECENT_LIMIT);
        }
    }
}

/// 网关共享状态。所有可变字段都用 `Mutex` 保护，便于被 axum 多线程处理与
/// Tauri command 并发访问。
pub struct GatewayState {
    pub config: Mutex<GatewayConfig>,
    pub cooldown: Mutex<HashMap<String, i64>>,
    pub stats: Mutex<Stats>,
    pub seq: AtomicU64,
    pub started_at: i64,
    pub client: Mutex<reqwest::Client>,
}

impl GatewayState {
    pub fn new() -> Arc<Self> {
        let cfg = load_config();
        let client = build_client(&cfg);
        Arc::new(Self {
            config: Mutex::new(cfg),
            cooldown: Mutex::new(HashMap::new()),
            stats: Mutex::new(Stats::default()),
            seq: AtomicU64::new(0),
            started_at: now_ms(),
            client: Mutex::new(client),
        })
    }

    /// 配置变更后重建带超时的上游客户端。
    pub fn rebuild_client(&self) {
        let cfg = self.config.lock().unwrap().clone();
        let client = build_client(&cfg);
        *self.client.lock().unwrap() = client;
    }

    fn config(&self) -> GatewayConfig {
        self.config.lock().unwrap().clone()
    }

    /// `/api/overview` 的完整快照。
    pub fn overview(&self) -> Value {
        let cfg = self.config();
        let pool = load_pool_with_helper(cfg.helper_fallback);
        let now = now_ms();
        let cooldowns = self.cooldown.lock().unwrap();
        let stats = self.stats.lock().unwrap();
        let active_id = pool.get(active_index(&pool)).map(|a| a.id.clone());

        let accounts: Vec<Value> = pool
            .iter()
            .map(|a| {
                let entry = stats.per_account.get(&a.id);
                let until = cooldowns.get(&a.id).copied().unwrap_or(0);
                json!({
                    "id": a.id,
                    "label": a.label,
                    "active": active_id.as_deref() == Some(a.id.as_str()),
                    "cooling": until > now,
                    "cooldownLeft": ((until - now).max(0) / 1000) as u64,
                    "ok": entry.map(|e| e.ok).unwrap_or(0),
                    "failed": entry.map(|e| e.failed).unwrap_or(0),
                    "lastUsed": entry.map(|e| e.last_used).unwrap_or(0),
                    "lastError": entry.map(|e| e.last_error.clone()).unwrap_or_default(),
                })
            })
            .collect();

        let models: Vec<Value> = cfg
            .models
            .iter()
            .map(|id| {
                let entry = stats.per_model.get(id);
                json!({
                    "id": id,
                    "calls": entry.map(|e| e.calls).unwrap_or(0),
                    "tokens": entry.map(|e| e.prompt_tokens + e.completion_tokens).unwrap_or(0),
                })
            })
            .collect();

        json!({
            "service": "codebuddy-gateway",
            "version": "1.0.0",
            "uptimeMs": now - self.started_at,
            "startedAt": self.started_at,
            "upstream": cfg.upstream,
            "host": cfg.host,
            "port": cfg.port,
            "enabled": cfg.enabled,
            "authEnabled": !cfg.key.is_empty(),
            "defaultModel": cfg.default_model,
            "reasoning": cfg.reasoning,
            "maxAttempts": cfg.max_attempts,
            "stats": {
                "requests": stats.requests,
                "ok": stats.ok,
                "failed": stats.failed,
                "rotated": stats.rotated,
                "promptTokens": stats.prompt_tokens,
                "completionTokens": stats.completion_tokens,
            },
            "accounts": accounts,
            "models": models,
            "quota": stats.last_quota,
        })
    }

    /// 最近请求日志（最多 100 条）。
    pub fn logs(&self) -> Value {
        let stats = self.stats.lock().unwrap();
        json!({ "logs": stats.recent.iter().take(100).cloned().collect::<Vec<_>>() })
    }

    /// 更新配置并持久化。
    pub fn save_config(&self, body: &Value) -> Result<Value, String> {
        let mut cfg = self.config();
        if let Some(model) = body.get("defaultModel").and_then(Value::as_str) {
            if !model.trim().is_empty() {
                cfg.default_model = model.to_string();
            }
        }
        match body.get("reasoning").and_then(Value::as_str) {
            Some("drop") | Some("text") => cfg.reasoning = body["reasoning"].as_str().unwrap_or("drop").to_string(),
            _ => {}
        }
        if let Some(enabled) = body.get("helperFallback").and_then(Value::as_bool) {
            cfg.helper_fallback = enabled;
        }
        if let Some(n) = body.get("maxAttempts").and_then(Value::as_i64) {
            let max = cfg.models.len().max(1) as i64;
            cfg.max_attempts = n.clamp(1, max) as usize;
        }
        if let Some(enabled) = body.get("enabled").and_then(Value::as_bool) {
            cfg.enabled = enabled;
        }
        save_config(&cfg).map_err(|e| format!("写配置失败：{e}"))?;
        {
            let mut guard = self.config.lock().unwrap();
            *guard = cfg.clone();
        }
        self.rebuild_client();
        Ok(json!({
            "ok": true,
            "config": {
                "defaultModel": cfg.default_model,
                "reasoning": cfg.reasoning,
                "helperFallback": cfg.helper_fallback,
                "maxAttempts": cfg.max_attempts,
                "enabled": cfg.enabled,
            }
        }))
    }

    /// 上游探测（`/api/probe`）。
    pub async fn probe(&self, model: Option<&str>) -> Value {
        let cfg = self.config();
        let model = match model {
            Some(m) if cfg.models.iter().any(|x| x == m) => m.to_string(),
            _ => cfg.default_model.clone(),
        };
        let started = now_ms();
        let payload = json!({
            "model": model,
            "messages": [{"role": "user", "content": "ping"}],
            "stream": true,
            "stream_options": {"include_usage": true},
            "max_tokens": clamp_max_tokens(Some(&json!(16))),
        });
        match call_with_rotation(self, &payload).await {
            Ok((upstream, account)) => {
                let mut text = String::new();
                let mut usage = Value::Null;
                let chunks = sse_values(upstream);
        futures_util::pin_mut!(chunks);
                while let Some(chunk) = chunks.next().await {
                    if chunk.get("usage").is_some() {
                        usage = chunk.get("usage").cloned().unwrap_or(Value::Null);
                    }
                    if let Some(content) = chunk
                        .pointer("/choices/0/delta/content")
                        .and_then(Value::as_str)
                    {
                        text.push_str(content);
                    }
                }
                json!({
                    "ok": true,
                    "model": model,
                    "account": account.label,
                    "ms": now_ms() - started,
                    "reply": text.chars().take(200).collect::<String>(),
                    "usage": usage,
                })
            }
            Err(err) => json!({
                "ok": false,
                "model": model,
                "ms": now_ms() - started,
                "error": err.message,
            }),
        }
    }
}

impl Default for GatewayState {
    fn default() -> Self {
        Self {
            config: Mutex::new(GatewayConfig::default()),
            cooldown: Mutex::new(HashMap::new()),
            stats: Mutex::new(Stats::default()),
            seq: AtomicU64::new(0),
            started_at: now_ms(),
            client: Mutex::new(build_client(&GatewayConfig::default())),
        }
    }
}

fn build_client(cfg: &GatewayConfig) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_millis(cfg.upstream_timeout_ms))
        .build()
        .unwrap_or_default()
}

/* ------------------------------------------------------------ 模型名归一化 */

/// 把客户端请求的模型名归一化为上游真实模型 ID。
pub fn resolve_model(cfg: &GatewayConfig, requested: &str) -> String {
    let name = requested.trim();
    if name.is_empty() {
        return cfg.default_model.clone();
    }
    // 原样命中（含用户自定义别名）优先
    if let Some(mapped) = cfg.model_map.get(name).and_then(Value::as_str) {
        if !mapped.is_empty() {
            return mapped.to_string();
        }
    }

    // 去掉客户端附加的装饰：`[1m]` 上下文标记、`:latest`、尾部日期戳等。
    // 例：`claude-fable-ccs-791410[1m]` → `claude-fable-ccs-791410`
    let lower = name.to_lowercase();
    let cleaned = strip_model_suffix(&lower);
    let bare = cleaned
        .strip_prefix("codebuddy/")
        .or_else(|| cleaned.strip_prefix("tencent/"))
        .or_else(|| cleaned.strip_prefix("cb/"))
        .or_else(|| cleaned.strip_prefix("anthropic/"))
        .unwrap_or(cleaned);

    if cfg.models.iter().any(|m| m == bare) {
        return bare.to_string();
    }
    if let Some(mapped) = cfg.model_map.get(bare).and_then(Value::as_str) {
        if !mapped.is_empty() {
            return mapped.to_string();
        }
    }
    if bare == "auto" {
        return cfg.default_model.clone();
    }

    // Claude Code 会把模型名换成 `<档位>-ccs-<hash>` 形态（CC Switch 生成），
    // 认不出 hash，但档位关键字还在，按档位映射即可。
    if bare.contains("haiku") {
        return "hy4-flash".to_string();
    }
    if bare.contains("opus") {
        return "deepseek-v4-pro".to_string();
    }
    if bare.contains("fable") {
        // Fable 是较新的档位名，按次旗舰处理
        return "glm-5.3".to_string();
    }
    if bare.contains("sonnet") {
        return cfg.default_model.clone();
    }
    cfg.default_model.clone()
}

/// 剥掉客户端给模型名加的装饰后缀。
///
/// - `[1m]` / `[1M]`：1M 上下文标记
/// - `:latest` 之类的 tag
/// - `-20250101` / `-2025-01-01` 尾部日期戳
fn strip_model_suffix(name: &str) -> &str {
    let mut out = name;
    // [1m] 这类方括号标记（可能出现在任意位置，取第一个 '[' 之前）
    if let Some(idx) = out.find('[') {
        out = &out[..idx];
    }
    // :tag
    if let Some(idx) = out.find(':') {
        out = &out[..idx];
    }
    out = out.trim_end_matches('-').trim();
    out
}

/// 上游多数模型会先输出 reasoning_content，思考吃掉额度后正文就是空的。
/// 设下限避免客户端传小值时只拿到空回复；上限按上游能力截断。
fn clamp_max_tokens(value: Option<&Value>) -> i64 {
    const FLOOR: i64 = 4096;
    const CEILING: i64 = 32_000;
    let n = value
        .and_then(Value::as_i64)
        .or_else(|| value.and_then(Value::as_f64).map(|f| f as i64))
        .unwrap_or(0);
    if n <= 0 {
        return 8192;
    }
    n.clamp(FLOOR, CEILING)
}

/* ------------------------------------------------------- Anthropic → OpenAI */

fn content_to_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// 把 Anthropic `/v1/messages` 请求体翻译成上游 OpenAI 流式请求体。
pub fn anthropic_to_openai(body: &Value, cfg: &GatewayConfig) -> Value {
    let mut messages: Vec<Value> = Vec::new();

    let system_text = match body.get("system") {
        Some(Value::Array(blocks)) => content_to_text(&Value::Array(blocks.clone())),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    };
    if !system_text.trim().is_empty() {
        messages.push(json!({"role": "system", "content": system_text}));
    }

    if let Some(list) = body.get("messages").and_then(Value::as_array) {
        for message in list {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("user");
            let content = message.get("content");

            if let Some(Value::String(text)) = content {
                messages.push(json!({"role": role, "content": text}));
                continue;
            }
            let Some(blocks) = content.and_then(Value::as_array) else {
                continue;
            };

            if role == "assistant" {
                let mut texts: Vec<String> = Vec::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            texts.push(text.to_string());
                        }
                    } else if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                        tool_calls.push(json!({
                            "id": block.get("id").cloned().unwrap_or(Value::Null),
                            "type": "function",
                            "function": {
                                "name": block.get("name").and_then(Value::as_str).unwrap_or(""),
                                "arguments": serde_json::to_string(&block.get("input").cloned().unwrap_or(json!({}))).unwrap_or_default(),
                            }
                        }));
                    }
                    // thinking / redacted_thinking 丢弃：上游不回签名，回传会被拒
                }
                let mut out = json!({"role": "assistant", "content": texts.concat()});
                if !tool_calls.is_empty() {
                    out["tool_calls"] = json!(tool_calls);
                }
                messages.push(out);
                continue;
            }

            // user 消息：可能同时含文本、图片和 tool_result
            let mut parts: Vec<Value> = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            parts.push(json!({"type": "text", "text": text}));
                        }
                    }
                    Some("image") => {
                        if let Some(data) = block.get("source").and_then(|s| s.get("data")) {
                            let media = block
                                .get("source")
                                .and_then(|s| s.get("media_type"))
                                .and_then(Value::as_str)
                                .unwrap_or("image/png");
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {"url": format!("data:{media};base64,{data}")},
                            }));
                        }
                    }
                    Some("tool_result") => {
                        // tool 消息必须排在紧随其后的 user 文本之前，所以这里立刻插入
                        let raw = block.get("content");
                        let text = match raw {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Array(items)) => items
                                .iter()
                                .filter(|x| x.get("type").and_then(Value::as_str) == Some("text"))
                                .filter_map(|x| x.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => serde_json::to_string(&raw.cloned().unwrap_or(Value::Null)).unwrap_or_default(),
                        };
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": block.get("tool_use_id").cloned().unwrap_or(Value::Null),
                            "content": text,
                        }));
                    }
                    _ => {}
                }
            }
            if !parts.is_empty() {
                let text_only = parts.iter().all(|p| p.get("type").and_then(Value::as_str) == Some("text"));
                if text_only {
                    let joined: String = parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .concat();
                    messages.push(json!({"role": "user", "content": joined}));
                } else {
                    messages.push(json!({"role": "user", "content": parts}));
                }
            }
        }
    }

    let mut payload = json!({
        "model": body.get("model").and_then(Value::as_str).unwrap_or(""),
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": clamp_max_tokens(body.get("max_tokens")),
    });

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let mapped: Vec<Value> = tools
            .iter()
            .filter(|t| t.get("name").and_then(Value::as_str).is_some())
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").and_then(Value::as_str).unwrap_or(""),
                        "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
                        "parameters": t.get("input_schema").cloned().unwrap_or(json!({"type":"object","properties":{}})),
                    }
                })
            })
            .collect();
        if !mapped.is_empty() {
            payload["tools"] = json!(mapped);
            if let Some(choice) = body.get("tool_choice") {
                match choice.get("type").and_then(Value::as_str) {
                    Some("any") => payload["tool_choice"] = json!("required"),
                    Some("tool") => {
                        if let Some(name) = choice.get("name").and_then(Value::as_str) {
                            payload["tool_choice"] = json!({"type":"function","function":{"name":name}});
                        }
                    }
                    Some("auto") => payload["tool_choice"] = json!("auto"),
                    Some("none") => payload["tool_choice"] = json!("none"),
                    _ => {}
                }
            }
        }
    }

    if let Some(seq) = body.get("stop_sequences").and_then(Value::as_array) {
        if !seq.is_empty() {
            payload["stop"] = json!(seq);
        }
    }
    if let Some(t) = body.get("temperature").and_then(Value::as_f64) {
        payload["temperature"] = json!(t);
    }
    if let Some(p) = body.get("top_p").and_then(Value::as_f64) {
        payload["top_p"] = json!(p);
    }
    let _ = cfg;
    payload
}

/// OpenAI 请求体 → 上游请求体（保持模型名归一化后的结果）。
pub fn openai_payload(body: &Value, model: &str) -> Value {
    let mut payload = json!({
        "model": model,
        "messages": body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default(),
        "stream": true,
        "stream_options": {"include_usage": true},
        "max_tokens": clamp_max_tokens(body.get("max_tokens").or_else(|| body.get("max_completion_tokens"))),
    });
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        if !tools.is_empty() {
            payload["tools"] = json!(tools);
        }
    }
    if let Some(tc) = body.get("tool_choice") {
        payload["tool_choice"] = tc.clone();
    }
    if let Some(stop) = body.get("stop") {
        if let Some(arr) = stop.as_array() {
            if !arr.is_empty() {
                payload["stop"] = stop.clone();
            }
        } else if let Some(s) = stop.as_str() {
            payload["stop"] = json!([s]);
        }
    }
    if let Some(t) = body.get("temperature").and_then(Value::as_f64) {
        payload["temperature"] = json!(t);
    }
    if let Some(p) = body.get("top_p").and_then(Value::as_f64) {
        payload["top_p"] = json!(p);
    }
    if body.get("response_format").is_some() {
        payload["response_format"] = body.get("response_format").cloned().unwrap_or(Value::Null);
    }
    payload
}

/* ------------------------------------------------------------ 上游调用 */

#[derive(Debug, Clone)]
pub struct UpstreamError {
    pub status: u16,
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// 发一次上游请求，拿回 Response（body 是 SSE 流）。
async fn fetch_upstream(
    client: &reqwest::Client,
    cfg: &GatewayConfig,
    payload: &Value,
    bearer: &str,
) -> Result<reqwest::Response, UpstreamError> {
    client
        .post(&cfg.upstream)
        .header("content-type", "application/json")
        .header("authorization", bearer)
        .header("accept", "text/event-stream")
        .json(payload)
        .send()
        .await
        .map_err(|e| UpstreamError {
            status: 502,
            code: 0,
            message: format!("连接上游失败：{e}"),
        })
}

/// 读上游错误体，尽力取出业务码。
async fn read_error(res: reqwest::Response) -> (i64, String) {
    let text = res.text().await.unwrap_or_default();
    let mut code = 0i64;
    let mut msg: String = text.chars().take(400).collect();
    if let Ok(json) = serde_json::from_str::<Value>(&text) {
        code = json
            .get("code")
            .and_then(Value::as_i64)
            .or_else(|| json.pointer("/error/code").and_then(Value::as_i64))
            .unwrap_or(0);
        let extracted = json
            .get("msg")
            .and_then(Value::as_str)
            .or_else(|| json.pointer("/error/message").and_then(Value::as_str))
            .or_else(|| json.pointer("/displayMsg/zh").and_then(Value::as_str));
        if let Some(m) = extracted {
            msg = m.to_string();
        }
    }
    (code, msg)
}

/// 带换号重试的调用。成功时返回 `(Response, account)`。
pub async fn call_with_rotation(
    state: &GatewayState,
    payload: &Value,
) -> Result<(reqwest::Response, PoolAccount), UpstreamError> {
    let cfg = state.config();
    let pool = load_pool_with_helper(cfg.helper_fallback);
    if pool.is_empty() {
        return Err(UpstreamError {
            status: 503,
            code: 0,
            message: "没有可用账号：~/.wb-switch/accounts.json 里找不到 access_token".to_string(),
        });
    }
    let order = candidate_order(state, &pool);
    let attempts = cfg.max_attempts.max(1);
    let mut last: Option<UpstreamError> = None;

    // 克隆一份 client 句柄：reqwest::Client 是 Arc 包裹的廉价句柄，
    // 克隆后不必持锁，避免网络等待期间阻塞配置更新。
    let client = state.client.lock().unwrap().clone();

    for account in order.into_iter().take(attempts) {
        let res = match fetch_upstream(&client, &cfg, payload, &account.bearer).await {
            Ok(res) => res,
            Err(err) => {
                last = Some(err.clone());
                {
                    let mut stats = state.stats.lock().unwrap();
                    let entry = stats.account_stat(&account.id);
                    entry.failed += 1;
                    entry.last_error = err.message.clone();
                }
                continue;
            }
        };

        if res.status().is_success() {
            {
                let mut stats = state.stats.lock().unwrap();
                let entry = stats.account_stat(&account.id);
                entry.last_used = now_ms();
            }
            return Ok((res, account));
        }

        let status = res.status().as_u16();
        let (code, msg) = read_error(res).await;
        let rotate = cfg.rotate_status.contains(&status) || cfg.quota_codes.contains(&code);
        let err = UpstreamError {
            status,
            code,
            message: if msg.is_empty() {
                format!("上游 HTTP {status}")
            } else {
                msg
            },
        };
        last = Some(err.clone());
        {
            let mut stats = state.stats.lock().unwrap();
            let entry = stats.account_stat(&account.id);
            entry.failed += 1;
            entry.last_error = if code != 0 {
                format!("HTTP {status} code={code}")
            } else {
                format!("HTTP {status}")
            };
            entry.last_used = now_ms();
            if rotate {
                stats.rotated += 1;
            }
        }
        if rotate {
            state
                .cooldown
                .lock()
                .unwrap()
                .insert(account.id.clone(), now_ms() + COOLDOWN_MS);
            continue;
        }
        return Err(err); // 非额度类错误（例如模型名不存在）换号也没用
    }

    Err(last.unwrap_or(UpstreamError {
        status: 503,
        code: 0,
        message: "所有账号都不可用".to_string(),
    }))
}

/// 候选账号顺序：从当前激活账号开始轮转，跳过仍在冷却的账号。
fn candidate_order(state: &GatewayState, pool: &[PoolAccount]) -> Vec<PoolAccount> {
    if pool.is_empty() {
        return Vec::new();
    }
    let now = now_ms();
    let start = active_index(pool);
    let rotated: Vec<PoolAccount> = (0..pool.len())
        .map(|i| pool[(start + i) % pool.len()].clone())
        .collect();
    let cooldowns = state.cooldown.lock().unwrap();
    let ready: Vec<PoolAccount> = rotated
        .iter()
        .filter(|a| cooldowns.get(&a.id).copied().unwrap_or(0) <= now)
        .cloned()
        .collect();
    if ready.is_empty() {
        rotated // 全在冷却就硬着头皮轮
    } else {
        ready
    }
}

/* ------------------------------------------------------------- SSE 解析 */

/// 把上游 SSE 流解析成一个个 JSON chunk（异步生成器）。
fn sse_values(res: reqwest::Response) -> impl futures_util::Stream<Item = Value> + Send + 'static {
    async_stream::stream! {
        let mut buffer = String::new();
        let mut stream = res.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let Ok(bytes) = chunk else { break };
            buffer.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(index) = buffer.find('\n') {
                let line = buffer[..index].trim_end_matches('\r').to_string();
                buffer.drain(..index + 1);
                if !line.starts_with("data:") {
                    continue;
                }
                let data = line[5..].trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    return;
                }
                if let Ok(value) = serde_json::from_str::<Value>(data) {
                    yield value;
                }
            }
        }
    }
}

fn sse_event(event: &str, data: &Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!(
        "event: {}\ndata: {}\n\n",
        event, data
    )))
}

fn sse_data(data: &Value) -> Result<Bytes, Infallible> {
    Ok(Bytes::from(format!("data: {}\n\n", data)))
}

/* ------------------------------------------------------------ 统计辅助 */

fn begin_request(
    state: &GatewayState,
    protocol: &str,
    model: &str,
    body: &Value,
    account: Option<&PoolAccount>,
) -> LogEntry {
    let id = state.seq.fetch_add(1, Ordering::SeqCst);
    let entry = LogEntry {
        id,
        at: now_ms(),
        protocol: protocol.to_string(),
        model: model.to_string(),
        stream: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
        messages: body.get("messages").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0),
        account: account.map(|a| a.label.clone()).unwrap_or_default(),
        account_id: account.map(|a| a.id.clone()).unwrap_or_default(),
        status: "running".to_string(),
        prompt_tokens: 0,
        completion_tokens: 0,
        ms: 0,
        error: String::new(),
    };
    {
        let mut stats = state.stats.lock().unwrap();
        stats.push_recent(entry.clone());
        stats.requests += 1;
    }
    entry
}

fn finish_request(state: &GatewayState, entry: LogEntry, usage: Option<&Value>, error: Option<String>) {
    let mut stats = state.stats.lock().unwrap();
    let mut entry = entry;
    entry.ms = now_ms() - entry.at;
    if let Some(usage) = usage {
        let prompt = usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let completion = usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        entry.prompt_tokens = prompt;
        entry.completion_tokens = completion;
        stats.prompt_tokens += prompt;
        stats.completion_tokens += completion;
        let model_stat = stats.model_stat(&entry.model);
        model_stat.prompt_tokens += prompt;
        model_stat.completion_tokens += completion;
        if usage.get("quota").is_some() {
            stats.last_quota = usage.get("quota").cloned();
        }
    }
    stats.model_stat(&entry.model).calls += 1;
    if let Some(error) = error {
        entry.status = "error".to_string();
        entry.error = error;
        stats.failed += 1;
    } else {
        entry.status = "ok".to_string();
        stats.ok += 1;
        if let Some(acc) = stats.per_account.get_mut(&entry.account_id) {
            acc.ok += 1;
        }
    }
    // 更新环形缓冲里同一条记录
    if let Some(slot) = stats.recent.iter_mut().find(|e| e.id == entry.id) {
        *slot = entry.clone();
    }
}

/* --------------------------------------------------- Anthropic 流式输出 */

const STOP_MAP: [(&str, &str); 5] = [
    ("tool_calls", "tool_use"),
    ("function_call", "tool_use"),
    ("length", "max_tokens"),
    ("stop", "end_turn"),
    ("content_filter", "end_turn"),
];

fn map_stop_reason(reason: &str) -> String {
    STOP_MAP
        .iter()
        .find(|(from, _)| *from == reason)
        .map(|(_, to)| to.to_string())
        .unwrap_or_else(|| "end_turn".to_string())
}

#[derive(Clone)]
struct AnthropicTool {
    block_index: i64,
    id: String,
    name: String,
}

fn close_block_events(
    open_kind: &mut Option<&'static str>,
    open_index: &mut i64,
) -> Vec<Result<Bytes, Infallible>> {
    if open_kind.is_none() {
        return Vec::new();
    }
    let index = *open_index;
    *open_kind = None;
    *open_index = -1;
    vec![sse_event(
        "content_block_stop",
        &json!({"type":"content_block_stop","index":index}),
    )]
}

fn open_text_events(
    open_kind: &mut Option<&'static str>,
    open_index: &mut i64,
    next_index: &mut i64,
) -> Vec<Result<Bytes, Infallible>> {
    if *open_kind == Some("text") {
        return Vec::new();
    }
    let mut events = close_block_events(open_kind, open_index);
    *open_index = *next_index;
    *next_index += 1;
    *open_kind = Some("text");
    events.push(sse_event(
        "content_block_start",
        &json!({"type":"content_block_start","index":*open_index,"content_block":{"type":"text","text":""}}),
    ));
    events
}

/// 把上游 OpenAI chunk 流转成 Anthropic SSE。
fn anthropic_sse(
    state: Arc<GatewayState>,
    upstream: reqwest::Response,
    model: String,
    entry: LogEntry,
) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    async_stream::stream! {
        let cfg = state.config();
        let mut started = false;
        let mut next_index: i64 = 0;
        let mut open_kind: Option<&'static str> = None;
        let mut open_index: i64 = -1;
        let mut tools: HashMap<i64, AnthropicTool> = HashMap::new();
        let mut stop_reason: Option<String> = None;
        let mut usage = json!({"input_tokens": 0, "output_tokens": 0});
        let mut message_id = format!("msg_{}", short_id());
        let chunks = sse_values(upstream);
        futures_util::pin_mut!(chunks);

        while let Some(chunk) = chunks.next().await {
            if !started {
                if let Some(id) = chunk.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        message_id = format!("msg_{id}");
                    }
                }
                started = true;
                yield sse_event("message_start", &json!({
                    "type": "message_start",
                    "message": {
                        "id": message_id,
                        "type": "message",
                        "role": "assistant",
                        "model": model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": 0, "output_tokens": 0},
                    }
                }));
            }

            if let Some(u) = chunk.get("usage") {
                if let Some(v) = u.get("prompt_tokens").or_else(|| u.get("input_tokens")).and_then(Value::as_i64) {
                    usage["input_tokens"] = json!(v);
                }
                if let Some(v) = u.get("completion_tokens").or_else(|| u.get("output_tokens")).and_then(Value::as_i64) {
                    usage["output_tokens"] = json!(v);
                }
            }

            let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|a| a.first()).cloned() else {
                continue;
            };
            let delta = choice.get("delta").cloned().unwrap_or(json!({}));

            if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
                if !reasoning.is_empty() {
                    if cfg.reasoning == "text" {
                        for ev in open_text_events(&mut open_kind, &mut open_index, &mut next_index) {
                            yield ev;
                        }
                        yield sse_event("content_block_delta", &json!({
                            "type":"content_block_delta","index":open_index,
                            "delta":{"type":"text_delta","text":reasoning}
                        }));
                    } else if cfg.reasoning == "thinking" && open_kind != Some("tool") {
                        for ev in open_text_events(&mut open_kind, &mut open_index, &mut next_index) {
                            yield ev;
                        }
                        yield sse_event("content_block_delta", &json!({
                            "type":"content_block_delta","index":open_index,
                            "delta":{"type":"text_delta","text":reasoning}
                        }));
                    }
                }
            }

            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                if !text.is_empty() {
                    for ev in open_text_events(&mut open_kind, &mut open_index, &mut next_index) {
                        yield ev;
                    }
                    yield sse_event("content_block_delta", &json!({
                        "type":"content_block_delta","index":open_index,
                        "delta":{"type":"text_delta","text":text}
                    }));
                }
            }

            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let key = call.get("index").and_then(Value::as_i64).unwrap_or(0);
                    let entry = match tools.get_mut(&key) {
                        Some(entry) => entry,
                        None => {
                            for ev in close_block_events(&mut open_kind, &mut open_index) {
                                yield ev;
                            }
                            let tool = AnthropicTool {
                                block_index: next_index,
                                id: call
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|id| !id.is_empty())
                                    .map(|id| id.to_string())
                                    .unwrap_or_else(|| format!("toolu_{}_{key}", short_id())),
                                name: call
                                    .pointer("/function/name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            };
                            let block_index = tool.block_index;
                            next_index += 1;
                            open_kind = Some("tool");
                            open_index = block_index;
                            yield sse_event("content_block_start", &json!({
                                "type":"content_block_start","index":block_index,
                                "content_block":{"type":"tool_use","id":tool.id,"name":tool.name,"input":{}}
                            }));
                            tools.insert(key, tool);
                            continue;
                        }
                    };
                    if entry.name.is_empty() {
                        if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                            entry.name = name.to_string();
                        }
                    }
                    if let Some(fragment) = call.pointer("/function/arguments").and_then(Value::as_str) {
                        if !fragment.is_empty() {
                            yield sse_event("content_block_delta", &json!({
                                "type":"content_block_delta","index":entry.block_index,
                                "delta":{"type":"input_json_delta","partial_json":fragment}
                            }));
                        }
                    }
                }
            }

            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                stop_reason = Some(map_stop_reason(reason));
            }
        }

        if !started {
            yield sse_event("message_start", &json!({
                "type":"message_start",
                "message":{
                    "id": message_id, "type":"message", "role":"assistant", "model": model,
                    "content":[], "stop_reason":null, "stop_sequence":null,
                    "usage":{"input_tokens":0,"output_tokens":0}
                }
            }));
        }
        for ev in close_block_events(&mut open_kind, &mut open_index) {
            yield ev;
        }
        let reason = stop_reason.clone().unwrap_or_else(|| {
            if tools.is_empty() { "end_turn".to_string() } else { "tool_use".to_string() }
        });
        yield sse_event("message_delta", &json!({
            "type":"message_delta",
            "delta":{"stop_reason":reason,"stop_sequence":null},
            "usage":usage
        }));
        yield sse_event("message_stop", &json!({"type":"message_stop"}));
        finish_request(&state, entry, Some(&usage), None);
    }
}

/// 聚合 OpenAI 流成一条 Anthropic 非流式消息。
async fn collect_as_anthropic(res: reqwest::Response, model: &str, cfg: &GatewayConfig) -> Value {
    let mut blocks: Vec<Value> = Vec::new();
    let mut tools: HashMap<i64, (String, String, String)> = HashMap::new();
    let mut text_buffer = String::new();
    let mut stop_reason: Option<String> = None;
    let mut usage = json!({"input_tokens": 0, "output_tokens": 0});
    let chunks = sse_values(res);
        futures_util::pin_mut!(chunks);

    while let Some(chunk) = chunks.next().await {
        if let Some(u) = chunk.get("usage") {
            if let Some(v) = u.get("prompt_tokens").or_else(|| u.get("input_tokens")).and_then(Value::as_i64) {
                usage["input_tokens"] = json!(v);
            }
            if let Some(v) = u.get("completion_tokens").or_else(|| u.get("output_tokens")).and_then(Value::as_i64) {
                usage["output_tokens"] = json!(v);
            }
        }
        let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|a| a.first()).cloned() else {
            continue;
        };
        let delta = choice.get("delta").cloned().unwrap_or(json!({}));
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
            if !reasoning.is_empty() && cfg.reasoning == "text" {
                text_buffer.push_str(reasoning);
            }
        }
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            text_buffer.push_str(text);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let key = call.get("index").and_then(Value::as_i64).unwrap_or(0);
                let entry = tools.entry(key).or_insert_with(|| (String::new(), String::new(), String::new()));
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        entry.0 = id.to_string();
                    }
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    entry.1.push_str(name);
                }
                if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                    entry.2.push_str(args);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            stop_reason = Some(map_stop_reason(reason));
        }
    }

    if !text_buffer.is_empty() {
        blocks.push(json!({"type":"text","text":text_buffer}));
    }
    let mut sorted: Vec<(i64, String, String, String)> = tools
        .into_iter()
        .map(|(k, (id, name, args))| (k, id, name, args))
        .collect();
    sorted.sort_by_key(|(k, ..)| *k);
    for (_, id, name, args) in sorted {
        let input = serde_json::from_str::<Value>(&args).unwrap_or(json!({}));
        blocks.push(json!({"type":"tool_use","id":id,"name":name,"input":input}));
    }

    json!({
        "id": format!("msg_{}", short_id()),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": if blocks.is_empty() { json!([{"type":"text","text":""}]) } else { json!(blocks) },
        "stop_reason": stop_reason.clone().unwrap_or_else(|| if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")) { "tool_use".to_string() } else { "end_turn".to_string() }),
        "stop_sequence": null,
        "usage": usage,
    })
}

/// 聚合 OpenAI 流成一条 OpenAI 非流式响应。
async fn collect_as_openai(res: reqwest::Response, model: &str, cfg: &GatewayConfig) -> Value {
    let mut id = format!("chatcmpl_{}", short_id());
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tools: HashMap<i64, (String, String, String)> = HashMap::new();
    let mut finish: Option<String> = None;
    let mut usage = Value::Null;
    let chunks = sse_values(res);
        futures_util::pin_mut!(chunks);

    while let Some(chunk) = chunks.next().await {
        if let Some(cid) = chunk.get("id").and_then(Value::as_str) {
            if !cid.is_empty() {
                id = cid.to_string();
            }
        }
        if chunk.get("usage").is_some() {
            usage = chunk.get("usage").cloned().unwrap_or(Value::Null);
        }
        let Some(choice) = chunk.get("choices").and_then(Value::as_array).and_then(|a| a.first()).cloned() else {
            continue;
        };
        let delta = choice.get("delta").cloned().unwrap_or(json!({}));
        if let Some(text) = delta.get("content").and_then(Value::as_str) {
            content.push_str(text);
        }
        if let Some(reason) = delta.get("reasoning_content").and_then(Value::as_str) {
            reasoning.push_str(reason);
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let key = call.get("index").and_then(Value::as_i64).unwrap_or(0);
                let entry = tools.entry(key).or_insert_with(|| (String::new(), String::new(), String::new()));
                if let Some(cid) = call.get("id").and_then(Value::as_str) {
                    if !cid.is_empty() {
                        entry.0 = cid.to_string();
                    }
                }
                if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                    entry.1.push_str(name);
                }
                if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                    entry.2.push_str(args);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            finish = Some(reason.to_string());
        }
    }

    let mut message = json!({"role":"assistant","content":content});
    if cfg.reasoning == "text" && !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tools.is_empty() {
        let mut calls = Vec::new();
        let mut keys: Vec<i64> = tools.keys().copied().collect();
        keys.sort_unstable();
        for key in keys {
            if let Some((call_id, name, args)) = tools.remove(&key) {
                let call_id = if call_id.is_empty() { format!("call_{key}") } else { call_id };
                calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "index": key,
                    "function": {"name": name, "arguments": args},
                }));
            }
        }
        message["tool_calls"] = json!(calls);
        if finish.is_none() {
            finish = Some("tool_calls".to_string());
        }
    }

    json!({
        "id": id,
        "object": "chat.completion",
        "created": now_ms() / 1000,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish.unwrap_or_else(|| "stop".to_string()),
            "logprobs": null,
        }],
        "usage": if usage.is_null() { json!({"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}) } else { usage },
    })
}

/* ------------------------------------------------------------- HTTP 层 */

fn json_response(status: StatusCode, body: Value) -> Response {
    let mut response = Json(body).into_response();
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("access-control-allow-origin", HeaderValue::from_static("*"));
    response
}

fn sse_response(
    stream: impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send + 'static,
) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream; charset=utf-8")
        .header("cache-control", "no-cache, no-transform")
        .header("connection", "keep-alive")
        .header("x-accel-buffering", "no")
        .header("access-control-allow-origin", "*")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

fn anthropic_error(status: StatusCode, message: &str) -> Response {
    let type_name = if status == StatusCode::UNAUTHORIZED {
        "authentication_error"
    } else {
        "api_error"
    };
    json_response(
        status,
        json!({"type":"error","error":{"type":type_name,"message":message}}),
    )
}

fn openai_error(status: StatusCode, message: &str) -> Response {
    json_response(
        status,
        json!({"error":{"message":message,"type":"upstream_error","code":status.as_u16()}}),
    )
}

fn unauthorized(cfg: &GatewayConfig, headers: &HeaderMap) -> bool {
    if cfg.key.is_empty() {
        return false;
    }
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let bearer = bearer
        .strip_prefix("Bearer ")
        .or_else(|| bearer.strip_prefix("bearer "))
        .unwrap_or(bearer)
        .trim();
    let api_key = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim();
    bearer != cfg.key && api_key != cfg.key
}

async fn read_body(req: axum::extract::Request) -> Result<Value, String> {
    let bytes = axum::body::to_bytes(req.into_body(), MAX_BODY)
        .await
        .map_err(|e| format!("读取请求体失败：{e}"))?;
    let raw = String::from_utf8_lossy(&bytes);
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str::<Value>(&raw).map_err(|e| format!("JSON 解析失败：{e}"))
}

/* ------------------------------------------------------------- 处理器 */

async fn handle_openai(State(state): State<Arc<GatewayState>>, req: axum::extract::Request) -> Response {
    let cfg = state.config();
    if unauthorized(&cfg, req.headers()) {
        return openai_error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    let body = match read_body(req).await {
        Ok(body) => body,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, &message),
    };
    let model = resolve_model(&cfg, body.get("model").and_then(Value::as_str).unwrap_or(""));
    let payload = openai_payload(&body, &model);
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    match call_with_rotation(&state, &payload).await {
        Ok((upstream, account)) => {
            let entry = begin_request(&state, "openai", &model, &body, Some(&account));
            if !stream {
                let collected = collect_as_openai(upstream, &model, &cfg).await;
                finish_request(&state, entry, collected.get("usage"), None);
                return json_response(StatusCode::OK, collected);
            }
            let stream = openai_sse(state.clone(), upstream, model, entry, cfg.clone());
            sse_response(stream)
        }
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
            openai_error(status, &err.message)
        }
    }
}

/// OpenAI 流式：透传上游 chunk，仅改写 id/model 并按配置处理 reasoning。
fn openai_sse(
    state: Arc<GatewayState>,
    upstream: reqwest::Response,
    model: String,
    entry: LogEntry,
    cfg: GatewayConfig,
) -> impl futures_util::Stream<Item = Result<Bytes, Infallible>> + Send + 'static {
    async_stream::stream! {
        let mut id = format!("chatcmpl_{}", short_id());
        let created = now_ms() / 1000;
        let mut last_usage = Value::Null;
        let chunks = sse_values(upstream);
        futures_util::pin_mut!(chunks);
        while let Some(chunk) = chunks.next().await {
            if let Some(cid) = chunk.get("id").and_then(Value::as_str) {
                if !cid.is_empty() {
                    id = cid.to_string();
                }
            }
            if chunk.get("usage").is_some() {
                last_usage = chunk.get("usage").cloned().unwrap_or(Value::Null);
            }
            let choice = chunk.get("choices").and_then(Value::as_array).and_then(|a| a.first()).cloned();
            let out = match choice {
                Some(choice) => {
                    let mut delta = choice.get("delta").cloned().unwrap_or(json!({}));
                    if cfg.reasoning == "drop" {
                        if let Some(map) = delta.as_object_mut() {
                            map.remove("reasoning_content");
                        }
                    }
                    json!({
                        "id": id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [{
                            "index": 0,
                            "delta": delta,
                            "finish_reason": choice.get("finish_reason").cloned().unwrap_or(Value::Null),
                            "logprobs": null,
                        }],
                        "usage": chunk.get("usage").cloned().unwrap_or(Value::Null),
                    })
                }
                None => json!({
                    "id": id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [],
                    "usage": chunk.get("usage").cloned().unwrap_or(Value::Null),
                }),
            };
            yield sse_data(&out);
        }
        finish_request(
            &state,
            entry,
            if last_usage.is_null() { None } else { Some(&last_usage) },
            None,
        );
        yield Ok(Bytes::from("data: [DONE]\n\n"));
    }
}

async fn handle_anthropic(
    State(state): State<Arc<GatewayState>>,
    req: axum::extract::Request,
) -> Response {
    let cfg = state.config();
    if unauthorized(&cfg, req.headers()) {
        return anthropic_error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    let body = match read_body(req).await {
        Ok(body) => body,
        Err(message) => return anthropic_error(StatusCode::BAD_REQUEST, &message),
    };
    let model = resolve_model(&cfg, body.get("model").and_then(Value::as_str).unwrap_or(""));
    let mut payload = anthropic_to_openai(&body, &cfg);
    payload["model"] = json!(model);
    let empty = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(|a| a.is_empty())
        .unwrap_or(true);
    if empty {
        return anthropic_error(StatusCode::BAD_REQUEST, "messages 不能为空");
    }
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    match call_with_rotation(&state, &payload).await {
        Ok((upstream, account)) => {
            let entry = begin_request(&state, "anthropic", &model, &body, Some(&account));
            if !stream {
                let collected = collect_as_anthropic(upstream, &model, &cfg).await;
                finish_request(&state, entry, collected.get("usage"), None);
                return json_response(StatusCode::OK, collected);
            }
            let stream = anthropic_sse(state.clone(), upstream, model, entry);
            sse_response(stream)
        }
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
            anthropic_error(status, &err.message)
        }
    }
}

fn list_models(cfg: &GatewayConfig) -> Value {
    let created = now_ms() / 1000;
    json!({
        "object": "list",
        "data": cfg.models.iter().map(|id| json!({
            "id": id, "object": "model", "created": created,
            "owned_by": "codebuddy", "display_name": id,
        })).collect::<Vec<_>>(),
    })
}

async fn count_tokens(State(state): State<Arc<GatewayState>>, req: axum::extract::Request) -> Response {
    let cfg = state.config();
    if unauthorized(&cfg, req.headers()) {
        return anthropic_error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    let body = match read_body(req).await {
        Ok(body) => body,
        Err(message) => return anthropic_error(StatusCode::BAD_REQUEST, &message),
    };
    // 上游没有对应接口，按 1 token ≈ 3 字符粗估，够 Claude Code 做上下文判断
    let mut chars: usize = 0;
    fn walk(node: &Value, counter: &mut usize) {
        match node {
            Value::String(s) => *counter += s.chars().count(),
            Value::Array(items) => items.iter().for_each(|item| walk(item, counter)),
            Value::Object(map) => map.values().for_each(|v| walk(v, counter)),
            _ => {}
        }
    }
    if let Some(messages) = body.get("messages") {
        walk(messages, &mut chars);
    }
    if let Some(system) = body.get("system") {
        walk(system, &mut chars);
    }
    if let Some(tools) = body.get("tools") {
        walk(tools, &mut chars);
    }
    json_response(
        StatusCode::OK,
        json!({"input_tokens": std::cmp::max(1, (chars as f64 / 3.0).ceil() as i64)}),
    )
}

/* ----------------------------------------------------------- 控制台 API */

async fn api_overview(State(state): State<Arc<GatewayState>>) -> Response {
    json_response(StatusCode::OK, state.overview())
}

async fn api_logs(State(state): State<Arc<GatewayState>>) -> Response {
    json_response(StatusCode::OK, state.logs())
}

async fn api_config(
    State(state): State<Arc<GatewayState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match read_body(req).await {
        Ok(body) => body,
        Err(message) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": message})),
    };
    match state.save_config(&body) {
        Ok(value) => json_response(StatusCode::OK, value),
        Err(message) => json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": message})),
    }
}

async fn api_probe(State(state): State<Arc<GatewayState>>, req: axum::extract::Request) -> Response {
    let body = match read_body(req).await {
        Ok(body) => body,
        Err(message) => return json_response(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": message})),
    };
    let model = body.get("model").and_then(Value::as_str);
    json_response(StatusCode::OK, state.probe(model).await)
}

async fn health(State(state): State<Arc<GatewayState>>) -> Response {
    let cfg = state.config();
    json_response(
        StatusCode::OK,
        json!({
            "ok": true,
            "service": "codebuddy-gateway",
            "upstream": cfg.upstream,
            "accounts": load_pool().len(),
            "defaultModel": cfg.default_model,
            "console": "/ui",
            "endpoints": ["/v1/models", "/v1/chat/completions", "/v1/messages", "/v1/messages/count_tokens"],
        }),
    )
}

/// 单个模型查询（`GET /v1/models/{id}`）。
///
/// **对未知模型也返回 200**，而不是 404：客户端（CC Switch / Claude Code）会先查
/// 这个端点确认模型可用，拿到 404 就报「model may not exist or you may not have
/// access to it」并在本地拦下请求——日志里连一条记录都没有，很难排查。
///
/// 网关本来的语义就是「认不出的模型名回落到 defaultModel」，这里保持一致：
/// 返回一个 `id` 为**回落后的真实模型**、`requested` 为原始名的条目。
async fn get_model(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
) -> Response {
    let cfg = state.config();
    if unauthorized(&cfg, &HeaderMap::new()) {
        return openai_error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    let created = now_ms() / 1000;
    let resolved = resolve_model(&cfg, &id);
    json_response(
        StatusCode::OK,
        json!({
            "id": resolved,
            "object": "model",
            "created": created,
            "owned_by": "codebuddy",
            "display_name": resolved,
            // 便于排查：原始请求名与是否发生回落
            "requested": id,
            "resolved": resolved,
        }),
    )
}

async fn models_list(State(state): State<Arc<GatewayState>>, req: axum::extract::Request) -> Response {
    let cfg = state.config();
    if unauthorized(&cfg, req.headers()) {
        return openai_error(StatusCode::UNAUTHORIZED, "invalid api key");
    }
    json_response(StatusCode::OK, list_models(&cfg))
}

/// CORS 预检：浏览器在发真实请求前先发 `OPTIONS`，不处理就会得到 405，
/// 前端表现为 `Load failed` / `Failed to fetch`。
///
/// 网关只监听回环地址，且客户端（含本 App 自己的 WebView）来源不固定
/// （`tauri://localhost`、`http://tauri.localhost`、`http://localhost:1420` 等），
/// 所以统一放开 `*`。这不扩大攻击面：能访问这个端口的人本来就在本机上。
async fn preflight(State(_state): State<Arc<GatewayState>>) -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header("access-control-allow-origin", "*")
        .header("access-control-allow-methods", "GET, POST, OPTIONS")
        .header(
            "access-control-allow-headers",
            "content-type, authorization, x-api-key, anthropic-version, anthropic-beta, \
             x-stainless-lang, x-stainless-package-version, x-stainless-os, \
             x-stainless-arch, x-stainless-runtime, x-stainless-runtime-version, \
             x-stainless-retry-count, x-stainless-timeout",
        )
        .header("access-control-max-age", "86400")
        .body(Body::empty())
        .expect("preflight response")
}

/// 构建网关的 axum 路由。桌面端与 HTTP server 共用。
pub fn router(state: Arc<GatewayState>) -> Router {
    Router::new()
        .route("/health", get(health).options(preflight))
        .route("/api/overview", get(api_overview).options(preflight))
        .route("/api/logs", get(api_logs).options(preflight))
        .route("/api/config", post(api_config).options(preflight))
        .route("/api/probe", post(api_probe).options(preflight))
        .route("/v1/models", get(models_list).options(preflight))
        .route("/v1/models/:id", get(get_model).options(preflight))
        .route("/v1/messages/count_tokens", post(count_tokens).options(preflight))
        .route("/v1/messages", post(handle_anthropic).options(preflight))
        .route("/v1/chat/completions", post(handle_openai).options(preflight))
        .route("/v1/completions", post(handle_openai).options(preflight))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 部分配置文件必须覆盖默认值、其余字段保持默认。
    ///
    /// 这条是回归护栏：早先 `load_config` 是"整份反序列化失败就全用默认"，
    /// 用户写 `{ "port": 9000 }` 会静默丢掉端口，与 Node 版
    /// `{ ...DEFAULTS, ...saved }` 的语义不一致。
    #[test]
    fn partial_config_overlays_defaults() {
        let mut merged = serde_json::to_value(GatewayConfig::default()).unwrap();
        let saved = json!({"port": 9000, "reasoning": "text"});
        merge_json(&mut merged, &saved);
        let cfg: GatewayConfig = serde_json::from_value(merged).unwrap();

        assert_eq!(cfg.port, 9000, "写进去的 port 必须生效");
        assert_eq!(cfg.reasoning, "text", "写进去的 reasoning 必须生效");
        assert_eq!(
            cfg.default_model, "deepseek-v4.1-flash",
            "没写的字段必须保持默认"
        );
        assert_eq!(cfg.models.len(), KNOWN_MODELS.len(), "models 缺省要用内置 16 个");
        assert_eq!(cfg.max_attempts, 4, "max_attempts 缺省保持默认");
        assert!(!cfg.enabled, "enabled 缺省应保持关闭");
    }

    /// 兼容 Node 版 config.json 的 camelCase 键名，免得用户手工改键名。
    #[test]
    fn config_accepts_node_camel_case_keys() {
        let mut merged = serde_json::to_value(GatewayConfig::default()).unwrap();
        let mut saved = json!({
            "defaultModel": "glm-5.3",
            "maxAttempts": 2,
            "upstreamTimeoutMs": 12345,
            "modelMap": {"claude-sonnet-4-5": "deepseek-v4-pro"},
        });
        normalize_saved_keys(&mut saved);
        merge_json(&mut merged, &saved);
        let cfg: GatewayConfig = serde_json::from_value(merged).unwrap();

        assert_eq!(cfg.default_model, "glm-5.3");
        assert_eq!(cfg.max_attempts, 2);
        assert_eq!(cfg.upstream_timeout_ms, 12345);
        assert_eq!(
            cfg.model_map.get("claude-sonnet-4-5").and_then(Value::as_str),
            Some("deepseek-v4-pro")
        );
    }

    /// 两种拼写同时出现时以 snake_case 为准，且不能触发 duplicate field。
    #[test]
    fn mixed_key_spellings_do_not_collide() {
        let mut merged = serde_json::to_value(GatewayConfig::default()).unwrap();
        let mut saved = json!({"defaultModel": "glm-5.2", "default_model": "kimi-k3"});
        normalize_saved_keys(&mut saved);
        merge_json(&mut merged, &saved);
        let cfg: GatewayConfig =
            serde_json::from_value(merged).expect("两种拼写不能撞成 duplicate field");

        assert_eq!(cfg.default_model, "kimi-k3", "snake_case 是本工具自己写的，优先");
    }

    /// 损坏的配置文件不能让网关起不来，回退默认值。
    #[test]
    fn corrupt_config_falls_back_to_defaults() {
        let merged = serde_json::to_value(GatewayConfig::default()).unwrap();
        assert!(merged.is_object(), "默认配置必须是对象");

        // 非对象的保存内容应被忽略，最终仍得到默认值
        let cfg: GatewayConfig = serde_json::from_value(Value::String("nope".into()))
            .unwrap_or_default();
        assert_eq!(cfg.port, 8327);
        assert_eq!(cfg.default_model, "deepseek-v4.1-flash");
    }

    /// 模型名归一化：显式别名 → 去前缀 → 精确匹配 → 档位映射 → 默认回落。
    #[test]
    fn resolve_model_normalizes_names() {
        let cfg = GatewayConfig::default();

        assert_eq!(resolve_model(&cfg, "deepseek-v4.1-flash"), "deepseek-v4.1-flash");
        assert_eq!(resolve_model(&cfg, "CODEBUDDY/glm-5.3"), "glm-5.3");
        assert_eq!(resolve_model(&cfg, "  kimi-k3  "), "kimi-k3");
        assert_eq!(resolve_model(&cfg, "claude-sonnet-4-5"), cfg.default_model);
        assert_eq!(resolve_model(&cfg, "claude-3-5-haiku"), "hy4-flash");
        assert_eq!(resolve_model(&cfg, "gpt-5-opus"), "deepseek-v4-pro");
        assert_eq!(resolve_model(&cfg, ""), cfg.default_model);
        assert_eq!(resolve_model(&cfg, "auto"), cfg.default_model);

        // 显式别名优先于档位映射
        let mut aliased = cfg.clone();
        aliased.model_map.insert(
            "claude-sonnet-4-5".into(),
            json!("glm-5.3"),
        );
        assert_eq!(resolve_model(&aliased, "claude-sonnet-4-5"), "glm-5.3");
    }

    /// Anthropic → OpenAI 的消息翻译：system、tool_use、tool_result、图片。
    #[test]
    fn anthropic_to_openai_translates_blocks() {
        let cfg = GatewayConfig::default();
        let body = json!({
            "model": "deepseek-v4.1-flash",
            "system": [{"type": "text", "text": "你是助手"}],
            "max_tokens": 100,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "北京天气？"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "我查一下"},
                    {"type": "tool_use", "id": "toolu_1", "name": "get_weather",
                     "input": {"city": "北京"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "晴 5℃"}
                ]}
            ],
            "tools": [{
                "name": "get_weather",
                "description": "查天气",
                "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
            }]
        });

        let payload = anthropic_to_openai(&body, &cfg);
        let messages = payload["messages"].as_array().unwrap();

        assert_eq!(messages[0]["role"], "system", "system 必须翻成 system 消息");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(
            messages[2]["content"], "我查一下",
            "assistant 文本必须拼成字符串"
        );
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "get_weather");
        assert!(
            messages[2]["tool_calls"][0]["function"]["arguments"]
                .as_str()
                .unwrap()
                .contains("北京"),
            "arguments 必须是 JSON 字符串"
        );
        assert_eq!(messages[3]["role"], "tool", "tool_result 必须翻成 tool 消息");
        assert_eq!(messages[3]["tool_call_id"], "toolu_1");
        assert_eq!(messages[3]["content"], "晴 5℃");

        let tools = payload["tools"].as_array().unwrap();
        assert_eq!(tools[0]["type"], "function");
        assert_eq!(tools[0]["function"]["name"], "get_weather");
        assert!(
            tools[0]["function"]["parameters"]["properties"].get("city").is_some(),
            "input_schema 必须翻成 parameters"
        );
    }

    /// max_tokens 下限 4096：思考吃额度后正文不能为空。
    #[test]
    fn max_tokens_has_floor_and_ceiling() {
        assert_eq!(clamp_max_tokens(None), 8192, "缺省用 8192");
        assert_eq!(clamp_max_tokens(Some(&json!(10))), 4096, "太小要抬到下限");
        assert_eq!(clamp_max_tokens(Some(&json!(999999))), 32_000, "太大要截到上限");
        assert_eq!(clamp_max_tokens(Some(&json!(8192))), 8192, "区间内原样");
        assert_eq!(clamp_max_tokens(Some(&json!(-5))), 8192, "非法值当缺省");
    }

    /// OpenAI stop → Anthropic stop_reason 映射。
    #[test]
    fn stop_reason_mapping() {
        assert_eq!(map_stop_reason("tool_calls"), "tool_use");
        assert_eq!(map_stop_reason("function_call"), "tool_use");
        assert_eq!(map_stop_reason("length"), "max_tokens");
        assert_eq!(map_stop_reason("stop"), "end_turn");
        assert_eq!(map_stop_reason("content_filter"), "end_turn");
        assert_eq!(map_stop_reason("whatever"), "end_turn", "未知值保守取 end_turn");
    }

    /// CORS 预检必须可用。
    ///
    /// 回归护栏：早先路由只注册了 POST，浏览器发预检 `OPTIONS` 得到 405，
    /// 前端表现为 `Load failed`——网关明明在跑，界面却完全用不了。
    #[test]
    fn preflight_headers_are_complete() {
        let response = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use axum::body::Body;
                use axum::http::Request;
                use tower::util::ServiceExt;
                let state = GatewayState::new();
                router(state)
                    .oneshot(
                        Request::builder()
                            .method("OPTIONS")
                            .uri("/v1/chat/completions")
                            .header("origin", "tauri://localhost")
                            .header("access-control-request-method", "POST")
                            .header("access-control-request-headers", "content-type")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });

        assert!(
            response.status().is_success(),
            "预检必须成功，实际 {}",
            response.status()
        );
        let headers = response.headers();
        assert_eq!(
            headers.get("access-control-allow-origin").and_then(|v| v.to_str().ok()),
            Some("*"),
            "缺少 allow-origin：浏览器会拦掉真实请求"
        );
        let methods = headers
            .get("access-control-allow-methods")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(methods.contains("POST"), "allow-methods 必须包含 POST");
        let allow_headers = headers
            .get("access-control-allow-headers")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        assert!(
            allow_headers.contains("content-type"),
            "allow-headers 必须包含 content-type"
        );
        assert!(
            allow_headers.contains("authorization") && allow_headers.contains("x-api-key"),
            "allow-headers 必须覆盖两种鉴权头"
        );
    }

    /// CC Switch 生成的模型名形态必须能识别。
    ///
    /// 回归护栏：`claude-fable-ccs-791410[1m]` 这类名字带 `-ccs-<hash>` 与 `[1m]`
    /// 标记，早先既剥不掉后缀也认不出 `fable` 档位，只能回落默认模型；
    /// 更糟的是 `GET /v1/models/{id}` 返回 404，客户端直接判定「模型不存在」。
    #[test]
    fn resolves_cc_switch_model_names() {
        let cfg = GatewayConfig::default();

        // 带 hash 与 1M 标记
        assert_eq!(
            resolve_model(&cfg, "claude-fable-ccs-791410[1m]"),
            "glm-5.3",
            "fable 档位应映射到次旗舰"
        );
        assert_eq!(resolve_model(&cfg, "claude-haiku-ccs-abc123[1m]"), "hy4-flash");
        assert_eq!(
            resolve_model(&cfg, "claude-opus-ccs-xyz[1m]"),
            "deepseek-v4-pro"
        );

        // 只带方括号标记
        assert_eq!(resolve_model(&cfg, "deepseek-v4.1-flash[1m]"), "deepseek-v4.1-flash");
        // :tag 后缀
        assert_eq!(resolve_model(&cfg, "glm-5.3:latest"), "glm-5.3");
        // 纯真实模型名不受影响
        assert_eq!(resolve_model(&cfg, "kimi-k3"), "kimi-k3");
    }

    /// 未知模型查询必须返回 200，不能 404。
    #[test]
    fn unknown_model_lookup_is_not_404() {
        let response = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                use axum::body::Body;
                use axum::http::Request;
                use tower::util::ServiceExt;
                let state = GatewayState::new();
                router(state)
                    .oneshot(
                        Request::builder()
                            .method("GET")
                            .uri("/v1/models/claude-fable-ccs-791410%5B1m%5D")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            });

        assert!(
            response.status().is_success(),
            "未知模型查询不能返回 404，实际 {}",
            response.status()
        );
    }
}


