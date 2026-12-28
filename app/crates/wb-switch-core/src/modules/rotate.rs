//! CodeBuddy CLI 账号自动轮换（防积分过期浪费）。
//!
//! 默认只切换至临期账号。可选策略在没有临期积分时优先消耗指定账号月度额度，
//! 再保留或选择其他有效账号。国内/国际是同一套 CLI，
//! 候选不按档位过滤；切号时由 `switch_active_account` 同步区域环境变量。
//! 只写 `~/.codebuddy-rotate/state.json`，不影响 WorkBuddy App。
//!
//! 防抖动约束（核心）：
//! - 冷却期：切换后 cooldown_minutes 内不重复切；
//! - 同级到期差异阈值：目标比当前账号早到期至少 min_gap_hours 才切，
//!   避免"三个账号都是明天到期"时来回切换。
//!
//! 存活门控与推迟提示（本轮起）：
//! - 只要存在**心跳新鲜**的 CLI 会话（`~/.codebuddy/sessions/*.json`）就跳过本次轮换：
//!   活进程持的是旧 key，切了也不生效，还会破坏「活进程 key == 当前账号」的不变式；
//!   旧版的「活跃保护」（按 transcript mtime 的 30 分钟窗口）已被它取代——那个判据
//!   管不住"开着但闲置"的会话，还会全量扫 `~/.codebuddy/projects`。
//! - 被门控拦下、但"除门控外本来会切换"时提示一次（受每日预算约束，见 `config`）。

use chrono::{Local, TimeZone};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use crate::modules::account;
use crate::modules::codebuddy_cli;
use crate::modules::config::{
    add_rotate_log, load_auto_rotate_config, load_rotate_logs, now_ms, try_consume_rotate_notify,
    RunFlagGuard, ROTATE_EXPIRY_THEN_PREFERRED,
};
use crate::modules::credits;
use crate::modules::variant::WbVariant;

static ROTATE_RUNNING: AtomicBool = AtomicBool::new(false);
static LAST_CHECK_AT: AtomicI64 = AtomicI64::new(0);
static LAST_SWITCH_AT: AtomicI64 = AtomicI64::new(0);

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// 存活门控跳过时的固定原因：轮换日志与"是否该提示"的判定都认这一条。
const SKIP_LIVE_SESSION_REASON: &str = "有 CodeBuddy CLI 会话在运行，暂不切换";

/// 推迟提示的通知标题（返回体里的 `notify.title` 与宿主投递用的是同一个值）。
const ROTATE_NOTIFY_TITLE: &str = "workbuddy-switch";

/// 仅临期策略的原有输入，同时作为轮换日志中的有效积分快照。
#[derive(Debug, Clone)]
pub struct Candidate {
    pub account_id: String,
    pub display_name: String,
    pub soonest_expire_at: Option<i64>,
    pub total_remaining: f64,
    pub valid: bool,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Urgent,
    Preferred,
    Normal,
}

impl Priority {
    fn label(self) -> &'static str {
        match self {
            Self::Urgent => "临期积分",
            Self::Preferred => "指定账号月度额度",
            Self::Normal => "普通积分",
        }
    }
}

#[derive(Default, Debug, Clone, Copy)]
struct Balance {
    remaining: f64,
    deadline: Option<i64>,
}

impl Balance {
    fn add(&mut self, remaining: f64, deadline: Option<i64>) {
        self.remaining += remaining;
        if let Some(ts) = deadline {
            self.deadline = Some(self.deadline.map_or(ts, |old| old.min(ts)));
        }
    }
}

#[derive(Debug)]
struct RankedCandidate {
    account: Candidate,
    priority: Priority,
    // 只比较本级积分。例如，赠送的长期积分不能补足月度额度的切换门槛。
    balance: Balance,
}

struct RotationPolicy<'a> {
    // None 为旧策略；新策略的空名单只有临期和普通两级。
    preferred: Option<HashSet<&'a str>>,
    urgency_ms: i64,
    gap_ms: i64,
    cooldown_ms: i64,
    min_remaining: f64,
}

impl<'a> RotationPolicy<'a> {
    fn from_config(cfg: &'a Value) -> Self {
        let preferred = (cfg["strategy"] == ROTATE_EXPIRY_THEN_PREFERRED).then(|| {
            cfg["preferred_account_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        });
        let hours = |key: &str, default| {
            cfg[key]
                .as_i64()
                .unwrap_or(default)
                .max(0)
                .saturating_mul(HOUR_MS)
        };
        Self {
            preferred,
            urgency_ms: hours("min_urgency_hours", 72),
            gap_ms: hours("min_gap_hours", 24),
            cooldown_ms: cfg["cooldown_minutes"]
                .as_i64()
                .unwrap_or(120)
                .max(1)
                .saturating_mul(60_000),
            min_remaining: cfg["min_remaining_credits"]
                .as_f64()
                .unwrap_or(0.0)
                .max(0.0),
        }
    }

    fn is_urgent(&self, deadline: Option<i64>, now: i64) -> bool {
        deadline.is_some_and(|ts| ts > now && ts - now <= self.urgency_ms)
    }
}

/// 账号级 expired 表示「有过期包」，不能用来否决同账号其他仍可用的包。
/// 用同一个决策时刻重查有效期，避免查询其他账号期间已经过期的额度入选。
fn to_candidate(
    account: &Value,
    credit: &Value,
    policy: &RotationPolicy,
    current_id: Option<&str>,
    now: i64,
) -> RankedCandidate {
    let id = account["id"].as_str().unwrap_or_default();
    let preferred = policy
        .preferred
        .as_ref()
        .is_some_and(|ids| ids.contains(id));
    let mut all = Balance::default();
    let mut urgent = Balance::default();
    let mut monthly = Balance::default();
    if !id.is_empty() && credit["ok"] == true {
        for resource in credit["resources"].as_array().into_iter().flatten() {
            let remaining = resource["remaining"].as_f64().unwrap_or(0.0);
            let reset = resource["monthlyResetAt"].as_i64();
            // 整份订阅到期与当期额度清零可能不是同一时刻，取先发生的那个。
            let deadline = resource["expireAt"].as_i64().into_iter().chain(reset).min();
            if remaining <= 0.0
                || resource["expired"] == true
                || resource["startsAt"].as_i64().is_some_and(|ts| ts > now)
                || deadline.is_some_and(|ts| ts <= now)
            {
                continue;
            }
            all.add(remaining, deadline);
            if policy.is_urgent(deadline, now) {
                urgent.add(remaining, deadline);
            }
            if preferred && reset.is_some() {
                monthly.add(remaining, deadline);
            }
        }
    }
    // 只限制切入。小额临期包未达门槛时，同一账号可凭充足的月度额度入选。
    let qualifies = |balance: Balance| {
        balance.remaining > 0.0
            && (policy.preferred.is_none()
                || current_id == Some(id)
                || balance.remaining >= policy.min_remaining)
    };
    let (priority, balance) = if qualifies(urgent) {
        (Priority::Urgent, urgent)
    } else if qualifies(monthly) {
        (Priority::Preferred, monthly)
    } else {
        (Priority::Normal, all)
    };
    RankedCandidate {
        account: Candidate {
            account_id: id.to_string(),
            display_name: account::account_display_name(account),
            soonest_expire_at: all.deadline,
            total_remaining: all.remaining,
            valid: all.remaining > 0.0,
            error: credit["error"].as_str().map(str::to_owned),
        },
        priority,
        balance,
    }
}

/// 测试辅助：按档位切分账号。生产轮换不再过滤，因为同一套 CLI 跨档位共用。
#[cfg(test)]
fn candidates_for_variant(accounts: &[Value], variant: WbVariant) -> Vec<Value> {
    accounts
        .iter()
        .filter(|account| WbVariant::from_account(account) == variant)
        .cloned()
        .collect()
}

/// 决策结果。
#[derive(Debug, PartialEq)]
pub enum Decision {
    /// 不切，附原因。
    Skip(String),
    /// 切到目标账号 id。
    Switch(String),
}

/// 兼容原有的仅临期决策接口。轮换周期直接使用积分包算出的候选。
#[allow(clippy::too_many_arguments)]
pub fn decide_target(
    candidates: &[Candidate],
    current_account_id: Option<&str>,
    last_switch_at_ms: Option<i64>,
    cooldown_ms: i64,
    min_gap_ms: i64,
    min_urgency_ms: i64,
    has_live_session: bool,
    min_remaining: f64,
) -> Decision {
    let now = now_ms();
    let policy = RotationPolicy {
        preferred: None,
        urgency_ms: min_urgency_ms,
        cooldown_ms,
        gap_ms: min_gap_ms,
        min_remaining,
    };
    let ranked: Vec<_> = candidates
        .iter()
        .map(|c| RankedCandidate {
            account: c.clone(),
            priority: if policy.is_urgent(c.soonest_expire_at, now) {
                Priority::Urgent
            } else {
                Priority::Normal
            },
            balance: Balance {
                remaining: c.total_remaining,
                deadline: c.soonest_expire_at,
            },
        })
        .collect();
    decide_ranked(
        &ranked,
        current_account_id,
        last_switch_at_ms,
        &policy,
        now,
        has_live_session,
    )
}

fn same_local_day(a: i64, b: i64) -> bool {
    let date = |ts| {
        Local
            .timestamp_millis_opt(ts)
            .single()
            .map(|dt| dt.date_naive())
    };
    matches!((date(a), date(b)), (Some(x), Some(y)) if x == y)
}

fn decide_ranked(
    candidates: &[RankedCandidate],
    current_id: Option<&str>,
    last_switch: Option<i64>,
    policy: &RotationPolicy,
    now: i64,
    has_live_session: bool,
) -> Decision {
    let is_current = |c: &RankedCandidate| current_id == Some(&c.account.account_id);
    let valid = candidates.iter().filter(|c| c.account.valid);
    let current = valid.clone().find(|c| is_current(c));
    let Some(target) = valid.min_by_key(|c| {
        // 门槛只限制切入。新策略下余额不足的账号不能挡住其他合格目标。
        let below_min = policy.preferred.is_some()
            && !is_current(c)
            && c.balance.remaining < policy.min_remaining;
        (
            below_min,
            c.priority,
            // 普通级只在当前不可用时另选账号，同级同时间则沿用当前账号。
            policy.preferred.is_some() && c.priority == Priority::Normal && !is_current(c),
            c.balance.deadline.unwrap_or(i64::MAX),
            !is_current(c),
        )
    }) else {
        return Decision::Skip("没有可用账号（查询失败/已过期/无剩余积分）".to_string());
    };
    if target.priority == Priority::Normal && policy.preferred.is_none() {
        return Decision::Skip(match target.balance.deadline {
            Some(ts) => format!(
                "所有账号到期都还早（最紧迫的还剩 {} 天），无需切换",
                (ts - now) / DAY_MS
            ),
            None => "没有即将到期的积分，无需切换".to_string(),
        });
    }
    if is_current(target) {
        return Decision::Skip(
            match target.priority {
                Priority::Urgent => "当前账号已是最紧迫账号",
                Priority::Preferred => "当前指定账号的月度额度仍可用",
                Priority::Normal => "当前账号仍有可用积分",
            }
            .to_string(),
        );
    }
    if last_switch.is_some_and(|ts| ts.saturating_add(policy.cooldown_ms) > now) {
        return Decision::Skip("处于切换冷却期".to_string());
    }
    if has_live_session {
        return Decision::Skip(SKIP_LIVE_SESSION_REASON.to_string());
    }
    if target.balance.remaining < policy.min_remaining {
        return Decision::Skip(format!(
            "目标账号剩余积分不足（{}，阈值 {}），不值得切换",
            target.balance.remaining, policy.min_remaining
        ));
    }
    if let Some(current) = current.filter(|c| c.priority == target.priority) {
        if let (Some(cur), Some(next)) = (current.balance.deadline, target.balance.deadline) {
            if target.priority == Priority::Preferred && same_local_day(cur, next) {
                return Decision::Skip("指定账号同日重置，保持当前账号".to_string());
            }
            if next < cur && cur - next < policy.gap_ms {
                return Decision::Skip(format!(
                    "目标到期仅早 {} 小时，未达切换阈值（{} 小时）",
                    (cur - next) / HOUR_MS,
                    policy.gap_ms / HOUR_MS
                ));
            }
        }
    }
    Decision::Switch(target.account.account_id.clone())
}

/// 目标账号剩余到期天数（向上取整，至少 1）：提示文案里的「N 天后到期」。
fn remaining_days_until(expire_at: i64, now: i64) -> i64 {
    let remaining = (expire_at - now).max(0);
    ((remaining + DAY_MS - 1) / DAY_MS).max(1)
}

/// 轮换推迟提示的通知内容（**唯一**构造点：标题与正文都在这里，措辞改动只应发生在此处）。
///
/// 口径说明：会话可能是"开着但闲置"，所以只说"检测到有会话在运行"，
/// 不能写"CLI 正在使用中"。
fn rotate_deferred_notify(
    target_name: &str,
    priority: Priority,
    remaining_days: Option<i64>,
) -> Value {
    let expiry = match (priority, remaining_days) {
        (Priority::Urgent, Some(days)) => format!("的积分 {days} 天后到期"),
        (Priority::Urgent, None) => "的积分即将到期".to_string(),
        (Priority::Preferred, _) => "的月度额度可优先使用".to_string(),
        (Priority::Normal, _) => "有可用积分".to_string(),
    };
    json!({
        "title": ROTATE_NOTIFY_TITLE,
        "body": format!(
            "「{target_name}」{expiry}，但检测到有 CodeBuddy CLI 会话在运行；重启 CLI 后新账号才会生效。"
        ),
    })
}

/// 「要提示谁」的判定：只有**真实原因就是存活门控**、并且把门控强制放开后决策链给出
/// `Switch` 时，才返回该目标账号；任何其它 Skip（紧迫度/已是目标/冷却/价值/防抖动）
/// 都说明"不是仅被会话拦下"，不值得打扰用户。
///
/// `decide_without_gate` 只有在前半段成立时才会被调用（重跑决策链不是免费操作）。
fn deferred_prompt_target(
    real_reason: &str,
    decide_without_gate: impl FnOnce() -> Decision,
) -> Option<String> {
    if real_reason != SKIP_LIVE_SESSION_REASON {
        return None;
    }
    match decide_without_gate() {
        Decision::Switch(target_id) => Some(target_id),
        Decision::Skip(_) => None,
    }
}

/// 一次轮换周期（后台定时任务 / 手动触发共用）。
pub async fn run_rotate_cycle() -> Value {
    let Some(_guard) = RunFlagGuard::try_acquire(&ROTATE_RUNNING) else {
        return json!({"status": "skipped", "reason": "already_running"});
    };

    let cfg = load_auto_rotate_config();
    if cfg.get("enabled").and_then(|v| v.as_bool()) != Some(true) {
        return json!({"status": "disabled"});
    }

    let accounts = account::load_accounts();
    let mut credits = Vec::with_capacity(accounts.len());
    for acc in &accounts {
        credits.push(credits::get_credit_expiry(acc).await);
    }

    // 查询所有账号可能跨越多次设置编辑。以查询结束时的开关、策略和名单为准。
    let cfg = load_auto_rotate_config();
    if cfg["enabled"] != true {
        return json!({"status": "disabled"});
    }
    let policy = RotationPolicy::from_config(&cfg);
    let cli_status = codebuddy_cli::status();
    let current_id = cli_status["activeAccountId"].as_str();

    let now = now_ms();
    let candidates: Vec<_> = accounts
        .iter()
        .zip(&credits)
        .map(|(acc, credit)| to_candidate(acc, credit, &policy, current_id, now))
        .collect();
    let last_switch = LAST_SWITCH_AT.load(Ordering::SeqCst);
    let last_switch_opt = (last_switch > 0).then_some(last_switch);
    // 存活门控：读 `~/.codebuddy/sessions/*.json` 的心跳（单次检查只读这里与 state.json，
    // 不再遍历 `~/.codebuddy/projects` 下的 transcript）。
    let has_live_session = codebuddy_cli::has_live_session(now);
    // 同一决策链跑两次：真实门控值 + 强制放开（只有"除门控外本会切换"时才提示）。
    let decide = |has_live_session: bool| {
        decide_ranked(
            &candidates,
            current_id,
            last_switch_opt,
            &policy,
            now,
            has_live_session,
        )
    };
    let decision = decide(has_live_session);

    LAST_CHECK_AT.store(now, Ordering::SeqCst);

    let mut log = json!({
        "ts": now,
        "action": "noop",
        "reason": Value::Null,
        "from": Value::Null,
        "to": Value::Null,
    });
    // 每次检查记录各账号积分快照（供观察后调整 min_remaining_credits）
    log["detail"] = json!(candidates
        .iter()
        .map(|c| json!({
            "name": c.account.display_name,
            "remaining": c.account.total_remaining,
            "soonestExpireAt": c.account.soonest_expire_at,
            "valid": c.account.valid,
            "priority": c.account.valid.then(|| c.priority.label()),
            "priorityRemaining": c.balance.remaining,
            "priorityDeadline": c.balance.deadline,
        }))
        .collect::<Vec<_>>());
    if let Some(id) = current_id {
        log["from"] = json!({"id": id, "name": cli_status.get("activeAccountName").cloned().unwrap_or_default()});
    }

    let mut notify: Option<Value> = None;
    let result = match decision {
        Decision::Skip(reason) => {
            log["action"] = json!("skipped");
            let mut reason = reason;
            // 门控跳过时再问一句：把门控强制放开会不会切？会 → 说明只是被会话拦住，
            // 值得提示一次（否则用户永远不知道积分快过期了）。
            let deferred_target = deferred_prompt_target(&reason, || decide(false));
            if let Some(target_id) = deferred_target {
                if try_consume_rotate_notify(now) {
                    let target = candidates
                        .iter()
                        .find(|c| c.account.account_id == target_id);
                    let name = target
                        .map(|c| c.account.display_name.clone())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| target_id.clone());
                    let days = target
                        .and_then(|c| c.balance.deadline)
                        .map(|expire_at| remaining_days_until(expire_at, now));
                    let priority = target.map(|c| c.priority).unwrap_or(Priority::Urgent);
                    notify = Some(rotate_deferred_notify(&name, priority, days));
                    reason = format!("{reason}（已提示）");
                } else {
                    reason = format!("{reason}（已达今日提示上限）");
                }
            }
            log["reason"] = json!(reason);
            let mut payload = json!({"status": "skipped", "reason": reason});
            if let Some(notify) = notify {
                payload["notify"] = notify;
            }
            payload
        }
        Decision::Switch(target_id) => {
            let target = candidates
                .iter()
                .find(|c| c.account.account_id == target_id);
            let target_name = target.map(|c| &c.account.display_name);
            let target_variant = accounts
                .iter()
                .find(|account| {
                    account.get("id").and_then(Value::as_str) == Some(target_id.as_str())
                })
                .map(WbVariant::from_account)
                .unwrap_or(WbVariant::Cn);
            log["to"] = json!({
                "id": target_id,
                "name": target_name,
                "variant": target_variant.as_str(),
            });
            match codebuddy_cli::switch_active_account(&target_id) {
                Ok(res) => {
                    LAST_SWITCH_AT.store(now, Ordering::SeqCst);
                    log["action"] = json!("switched");
                    log["reason"] = json!(target.map(|c| c.priority.label()));
                    json!({"status": "switched", "to": target_id, "detail": res})
                }
                Err(e) => {
                    log["action"] = json!("error");
                    log["reason"] = json!(e);
                    json!({"status": "error", "error": e})
                }
            }
        }
    };
    add_rotate_log(&log);
    result
}

/// 轮换状态（配置 + 上次检查/切换 + 当前 CLI 账号），供前端展示。
pub fn rotate_status() -> Value {
    let cfg = load_auto_rotate_config();
    let cli_status = codebuddy_cli::status();
    let last_check = LAST_CHECK_AT.load(Ordering::SeqCst);
    let last_switch = LAST_SWITCH_AT.load(Ordering::SeqCst);
    json!({
        "config": cfg,
        "cliConfigured": cli_status.get("configured").cloned().unwrap_or(json!(false)),
        "activeAccountId": cli_status.get("activeAccountId").cloned().unwrap_or_default(),
        "activeAccountName": cli_status.get("activeAccountName").cloned().unwrap_or_default(),
        "lastCheckAt": (last_check > 0).then_some(last_check),
        "lastSwitchAt": (last_switch > 0).then_some(last_switch),
    })
}

/// 最近轮换日志（新→旧）。
pub fn rotate_logs() -> Vec<Value> {
    let mut logs = load_rotate_logs();
    logs.reverse();
    logs
}

#[cfg(test)]
mod tests {
    use super::*;

    const GAP: i64 = 24 * 3_600_000; // 防抖动差异阈值
    const URG: i64 = 72 * 3_600_000; // 紧迫度阈值

    const NOW: i64 = 1_800_000_000_000;

    fn preferred_config() -> Value {
        json!({
            "strategy": ROTATE_EXPIRY_THEN_PREFERRED,
            "preferred_account_ids": ["a", "b", "c", "d"],
        })
    }

    fn pack(hours: i64, amount: f64) -> Value {
        json!({ "expireAt": NOW + hours * HOUR_MS, "remaining": amount })
    }

    fn quota(hours: i64, amount: f64) -> Value {
        json!({ "monthlyResetAt": NOW + hours * HOUR_MS, "remaining": amount })
    }

    fn ranked(
        id: &str,
        packs: &[Value],
        policy: &RotationPolicy,
        current: &str,
    ) -> RankedCandidate {
        to_candidate(
            &json!({"id": id, "nickname": "同名账号"}),
            &json!({"ok": true, "resources": packs}),
            policy,
            Some(current),
            NOW,
        )
    }

    fn choose(cfg: &Value, current: &str, accounts: &[(&str, Vec<Value>)]) -> Decision {
        let policy = RotationPolicy::from_config(cfg);
        let candidates: Vec<_> = accounts
            .iter()
            .map(|(id, packs)| ranked(id, packs, &policy, current))
            .collect();
        decide_ranked(&candidates, Some(current), None, &policy, NOW, false)
    }

    #[test]
    fn urgent_preempts_across_the_boundary_then_returns_to_monthly_credit() {
        let cfg = preferred_config();
        let mut accounts = [
            ("a", vec![quota(73, 2000.0)]),
            ("e", vec![pack(72, 0.25), pack(500, 1200.0)]),
            ("f", vec![pack(73, 800.0)]),
        ];
        assert_eq!(choose(&cfg, "a", &accounts), Decision::Switch("e".into()));
        accounts[1].1[0]["remaining"] = json!(0);
        assert_eq!(choose(&cfg, "e", &accounts), Decision::Switch("a".into()));
        // 临期窗口可配置，不使用固定的 72 小时或积分页的 7 天标记。
        accounts[1].1[0]["remaining"] = json!(1);
        let mut narrow = cfg;
        narrow["min_urgency_hours"] = json!(71);
        assert_eq!(
            choose(&narrow, "e", &accounts),
            Decision::Switch("a".into())
        );
    }

    #[test]
    fn monthly_uses_reset_not_other_credit_and_returns_after_renewal() {
        let cfg = preferred_config();
        let mut accounts = [
            ("e", vec![pack(100, 100.0)]),
            ("a", vec![quota(300, 2100.0), pack(96, 50.0)]),
            ("b", vec![quota(132, 2000.0), pack(500, 800.0)]),
            ("c", vec![quota(120, 0.0), pack(101, 500.0)]),
            ("d", vec![quota(170, 1.0)]),
        ];
        // e 的普通积分更早到期，a 还有一个较早到期的奖励包，均不影响 b 优先。
        assert_eq!(choose(&cfg, "e", &accounts), Decision::Switch("b".into()));
        assert_eq!(choose(&cfg, "a", &accounts), Decision::Switch("b".into()));
        accounts[2].1[0]["remaining"] = json!(0);
        assert_eq!(choose(&cfg, "b", &accounts), Decision::Switch("d".into()));
        accounts[4].1[0]["remaining"] = json!(0);
        assert_eq!(choose(&cfg, "d", &accounts), Decision::Switch("a".into()));
        accounts[1].1[0]["remaining"] = json!(0);
        assert!(matches!(choose(&cfg, "e", &accounts), Decision::Skip(_)));
        accounts[3].1[0] = quota(720, 2000.0);
        assert_eq!(choose(&cfg, "e", &accounts), Decision::Switch("c".into()));
    }

    #[test]
    fn same_local_reset_day_sticks_even_with_gap_disabled() {
        let mut cfg = preferred_config();
        cfg["min_gap_hours"] = json!(0);
        let policy = RotationPolicy::from_config(&cfg);
        let day = Local
            .timestamp_millis_opt(NOW + 6 * DAY_MS)
            .unwrap()
            .date_naive();
        let at = |hour| {
            day.and_hms_opt(hour, 0, 0)
                .unwrap()
                .and_local_timezone(Local)
                .unwrap()
                .timestamp_millis()
        };
        let mut candidates: Vec<_> = [("a", 8), ("b", 17)]
            .into_iter()
            .map(|(id, hour)| {
                ranked(
                    id,
                    &[json!({"remaining": 1, "monthlyResetAt": at(hour)})],
                    &policy,
                    "b",
                )
            })
            .collect();
        let run = |cs: &[RankedCandidate]| decide_ranked(cs, Some("b"), None, &policy, NOW, false);
        assert!(matches!(run(&candidates), Decision::Skip(_)));
        candidates[1].account.valid = false;
        assert_eq!(run(&candidates), Decision::Switch("a".into()));
    }

    #[test]
    fn same_priority_gap_and_ties_only_protect_valid_current_accounts() {
        let cfg = preferred_config();
        let accounts = [("a", vec![quota(100, 1.0)]), ("b", vec![quota(123, 1.0)])];
        assert!(matches!(choose(&cfg, "b", &accounts), Decision::Skip(_)));
        let urgent = [("e", vec![pack(10, 1.0)]), ("f", vec![pack(33, 1.0)])];
        assert!(matches!(choose(&cfg, "f", &urgent), Decision::Skip(_)));
        let tied = [("e", vec![pack(10, 1.0)]), ("f", vec![pack(10, 1.0)])];
        assert!(matches!(choose(&cfg, "f", &tied), Decision::Skip(_)));
        let gap = [("e", vec![pack(10, 1.0)]), ("f", vec![pack(34, 1.0)])];
        assert_eq!(choose(&cfg, "f", &gap), Decision::Switch("e".into()));
    }

    #[test]
    fn only_effective_packages_contribute_even_if_aggregate_is_expired() {
        let cfg = preferred_config();
        let policy = RotationPolicy::from_config(&cfg);
        let credit = json!({
            "ok":true, "expired":true, "soonestExpireAt":NOW-1, "totalRemaining":9999,
            "resources":[pack(-1, 200.0), pack(0, 200.0), pack(1, 0.0),
                {"remaining":42, "expired":true}, {"startsAt":NOW+1, "remaining":42},
                {"expireAt":NOW + DAY_MS, "monthlyResetAt":NOW, "remaining":20},
                {"expireAt":NOW + 30*DAY_MS, "monthlyResetAt":NOW + 2*DAY_MS, "remaining":2},
                pack(24, 0.5), {"remaining":50, "expireAt":null}]
        });
        let c = to_candidate(&json!({"id":"a"}), &credit, &policy, None, NOW);
        assert!(c.account.valid);
        assert_eq!(c.account.total_remaining, 52.5);
        assert_eq!(c.priority, Priority::Urgent);
        assert_eq!(c.balance.remaining, 2.5);
        assert_eq!(c.balance.deadline, Some(NOW + DAY_MS));
        for bad in [
            json!({"ok":false,"resources":[pack(1, 99.0)]}),
            json!({"ok":true,"totalRemaining":500,"resources":[]}),
            json!({"ok":true,"resources":[pack(-1, 100.0),quota(96,0.0)]}),
        ] {
            assert!(
                !to_candidate(&json!({"id":"b"}), &bad, &policy, None, NOW)
                    .account
                    .valid
            );
        }
    }

    #[test]
    fn missing_legacy_and_unknown_strategy_ignore_the_list_and_skip_normal_fallback() {
        let accounts = [("e", vec![]), ("a", vec![quota(180, 100.0)])];
        for strategy in [Value::Null, json!("expiry_only"), json!("future")] {
            let mut cfg = preferred_config();
            cfg["strategy"] = strategy;
            assert!(matches!(choose(&cfg, "e", &accounts), Decision::Skip(_)));
            assert_eq!(
                choose(
                    &cfg,
                    "a",
                    &[("a", vec![quota(180, 1.0)]), ("f", vec![pack(24, 1.0)])]
                ),
                Decision::Switch("f".into())
            );
        }
        assert_eq!(
            choose(&preferred_config(), "e", &accounts),
            Decision::Switch("a".into())
        );
    }

    #[test]
    fn preferred_ids_not_names_and_normal_fallback_preserves_current() {
        let mut cfg = preferred_config();
        let accounts = [
            ("e", vec![quota(128, 100.0)]),
            ("f", vec![json!({"remaining":30})]),
            ("a", vec![pack(160, 100.0)]),
        ];
        assert!(matches!(choose(&cfg, "f", &accounts), Decision::Skip(_)));
        assert_eq!(
            choose(&cfg, "gone", &accounts),
            Decision::Switch("e".into())
        );
        cfg["preferred_account_ids"] = json!(["gone", "e"]);
        assert_eq!(choose(&cfg, "a", &accounts), Decision::Switch("e".into()));
        cfg["preferred_account_ids"] = json!([]);
        assert!(matches!(choose(&cfg, "a", &accounts), Decision::Skip(_)));
    }

    #[test]
    fn minimum_ignores_unrelated_long_term_balances_and_does_not_block_other_targets() {
        let mut cfg = preferred_config();
        cfg["min_remaining_credits"] = json!(10);
        let accounts = [
            ("e", vec![pack(1, 2.0), pack(300, 2000.0)]),
            ("a", vec![quota(100, 1.0), pack(500, 1000.0)]),
            ("b", vec![quota(150, 10.0)]),
            ("f", vec![pack(300, 1000.0)]),
        ];
        assert_eq!(choose(&cfg, "f", &accounts), Decision::Switch("b".into()));
        assert!(matches!(choose(&cfg, "a", &accounts), Decision::Skip(_)));
        let mixed = [
            ("a", vec![pack(6, 0.25), quota(140, 100.0)]),
            ("b", vec![quota(180, 200.0)]),
            ("f", vec![pack(300, 1000.0)]),
        ];
        assert_eq!(choose(&cfg, "f", &mixed), Decision::Switch("a".into()));
    }

    #[test]
    fn all_tiers_respect_cooldown_live_sessions_and_deferred_notification_rules() {
        let cfg = preferred_config();
        let policy = RotationPolicy::from_config(&cfg);
        for (tier, resource) in [
            (Priority::Urgent, pack(1, 1.0)),
            (Priority::Preferred, quota(100, 20.0)),
            (Priority::Normal, pack(200, 2.0)),
        ] {
            let candidates = [ranked("a", &[resource], &policy, "empty")];
            assert_eq!(candidates[0].priority, tier);
            let run =
                |last, live| decide_ranked(&candidates, Some("empty"), last, &policy, NOW, live);
            assert_eq!(
                run(Some(NOW - HOUR_MS), false),
                Decision::Skip("处于切换冷却期".into())
            );
            assert_eq!(
                run(None, true),
                Decision::Skip(SKIP_LIVE_SESSION_REASON.into())
            );
            assert_eq!(
                deferred_prompt_target(SKIP_LIVE_SESSION_REASON, || run(None, false)).as_deref(),
                Some("a")
            );
            assert_eq!(
                run(Some(NOW - 2 * HOUR_MS), false),
                Decision::Switch("a".into())
            );
            let notice = rotate_deferred_notify("a", tier, Some(1));
            assert_eq!(
                notice["body"].as_str().unwrap().contains("天后到期"),
                tier == Priority::Urgent
            );
        }
    }

    fn cand(id: &str, expire_at: Option<i64>, remaining: f64, valid: bool) -> Candidate {
        Candidate {
            account_id: id.to_string(),
            display_name: id.to_string(),
            soonest_expire_at: expire_at,
            total_remaining: remaining,
            valid,
            error: None,
        }
    }

    /// 默认参数调用：无冷却、无存活会话、无价值过滤。
    fn dt(candidates: &[Candidate], current: Option<&str>) -> Decision {
        decide_target(candidates, current, None, 0, GAP, URG, false, 0.0)
    }

    /// 同一套 CLI：候选辅助仍可按档位切分，但轮换主路径不再只用国内账号。
    #[test]
    fn rotation_candidates_can_be_split_or_combined_by_variant() {
        let accounts = vec![
            json!({"id": "cn-1", "uid": "u-1"}),
            json!({"id": "ai-1", "uid": "u-2", "variant": "ai"}),
            json!({"id": "ai-2", "uid": "u-3", "domain": "www.workbuddy.ai"}),
        ];

        let cn = candidates_for_variant(&accounts, WbVariant::Cn);
        assert_eq!(cn.len(), 1);
        assert_eq!(cn[0]["id"], "cn-1");

        let ai = candidates_for_variant(&accounts, WbVariant::Ai);
        assert_eq!(ai.len(), 2);
        assert_eq!(accounts.len(), 3);
        assert!(ai
            .iter()
            .all(|a| a["variant"] == "ai" || a["domain"] == "www.workbuddy.ai"));
        assert!(ai.iter().all(|a| a["id"] != "cn-1"));
    }

    #[test]
    fn switches_to_most_urgent_account() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 30 * 24 * 3_600_000), 100.0, true),
            cand("b", Some(now + 24 * 3_600_000), 50.0, true),
        ];
        assert_eq!(
            dt(&candidates, Some("a")),
            Decision::Switch("b".to_string())
        );
    }

    #[test]
    fn noop_when_current_is_most_urgent() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 24 * 3_600_000), 50.0, true),
            cand("b", Some(now + 30 * 24 * 3_600_000), 100.0, true),
        ];
        assert_eq!(
            dt(&candidates, Some("a")),
            Decision::Skip("当前账号已是最紧迫账号".to_string())
        );
    }

    #[test]
    fn skips_when_gap_below_threshold() {
        // 目标 c 比当前 a 早到期，但差异 < 24h → 不切（防抖动）
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 24 * 3_600_000), 50.0, true),
            cand("b", Some(now + 22 * 3_600_000), 60.0, true),
            cand("c", Some(now + 21 * 3_600_000), 70.0, true),
        ];
        assert_eq!(
            dt(&candidates, Some("a")),
            Decision::Skip("目标到期仅早 3 小时，未达切换阈值（24 小时）".to_string())
        );
    }

    #[test]
    fn switches_when_gap_above_threshold() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 30 * 24 * 3_600_000), 100.0, true),
            cand("b", Some(now + 24 * 3_600_000), 50.0, true),
        ];
        assert_eq!(
            dt(&candidates, Some("a")),
            Decision::Switch("b".to_string())
        );
    }

    #[test]
    fn respects_cooldown() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 30 * 24 * 3_600_000), 100.0, true),
            cand("b", Some(now + 24 * 3_600_000), 50.0, true),
        ];
        // 刚切过（10 分钟前），冷却 30 分钟 → 不切
        assert_eq!(
            decide_target(
                &candidates,
                Some("a"),
                Some(now - 10 * 60_000),
                30 * 60_000,
                GAP,
                URG,
                false,
                0.0
            ),
            Decision::Skip("处于切换冷却期".to_string())
        );
        // 冷却结束 → 切
        assert_eq!(
            decide_target(
                &candidates,
                Some("a"),
                Some(now - 40 * 60_000),
                30 * 60_000,
                GAP,
                URG,
                false,
                0.0
            ),
            Decision::Switch("b".to_string())
        );
    }

    #[test]
    fn expired_and_failed_accounts_excluded() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 2 * 24 * 3_600_000), 100.0, true),
            cand("expired", Some(now - 3_600_000), 0.0, false),
            cand("failed", None, 0.0, false),
        ];
        assert_eq!(
            dt(&candidates, Some("expired")),
            Decision::Switch("a".to_string())
        );
    }

    #[test]
    fn no_valid_candidates_skips() {
        let candidates = vec![
            cand("a", Some(now_ms()), 0.0, false),
            cand("b", None, 0.0, false),
        ];
        assert_eq!(
            dt(&candidates, Some("a")),
            Decision::Skip("没有可用账号（查询失败/已过期/无剩余积分）".to_string())
        );
    }

    #[test]
    fn skips_when_nothing_urgent() {
        // 所有账号 5 天后才过期：最紧迫剩余 > 72h → 不切。
        // 目标账号额外多给 1 分钟余量：判定函数会重新采样 now_ms()，
        // 若两次采样跨过 1 毫秒，截断除法会把「5 天」打成「4 天」。
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 6 * 24 * 3_600_000), 100.0, true),
            cand("b", Some(now + 5 * 24 * 3_600_000 + 60_000), 50.0, true),
        ];
        assert_eq!(
            dt(&candidates, Some("a")),
            Decision::Skip("所有账号到期都还早（最紧迫的还剩 5 天），无需切换".to_string())
        );
    }

    /// 存活门控：有 CLI 会话在跑 → 固定 reason 跳过；放开后同一条链会切。
    #[test]
    fn live_session_gate_skips_and_switches_once_the_session_is_gone() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 30 * DAY_MS), 100.0, true),
            cand("b", Some(now + DAY_MS), 50.0, true),
        ];
        assert_eq!(
            decide_target(&candidates, Some("a"), None, 0, GAP, URG, true, 0.0),
            Decision::Skip(SKIP_LIVE_SESSION_REASON.to_string()),
            "门控命中时 reason 必须固定，提示判定依赖它"
        );
        assert_eq!(
            decide_target(&candidates, Some("a"), None, 0, GAP, URG, false, 0.0),
            Decision::Switch("b".to_string()),
            "放开门控后其余条件满足 → 会切"
        );
    }

    /// 门控被拦下但"放开也不会切"时不产生提示（这里覆盖两种典型原因）。
    #[test]
    fn gate_skip_without_a_real_target_does_not_prompt() {
        let now = now_ms();
        // ① 两个账号到期差 < min_gap_hours：放开也只会 Skip（防抖动）。
        let close_expiry = vec![
            cand("a", Some(now + DAY_MS), 50.0, true),
            cand("b", Some(now + 21 * HOUR_MS), 70.0, true),
        ];
        assert_eq!(
            decide_target(&close_expiry, Some("a"), None, 0, GAP, URG, true, 0.0),
            Decision::Skip(SKIP_LIVE_SESSION_REASON.to_string())
        );
        assert!(
            !matches!(
                decide_target(&close_expiry, Some("a"), None, 0, GAP, URG, false, 0.0),
                Decision::Switch(_)
            ),
            "差异未达阈值 → 不该提示"
        );

        // ② 当前账号已是最紧迫账号：决策链在门控之前就拦下了，同样"不是仅因门控被拦"。
        let already_target = vec![
            cand("a", Some(now + DAY_MS), 50.0, true),
            cand("b", Some(now + 30 * DAY_MS), 100.0, true),
        ];
        assert_eq!(
            decide_target(&already_target, Some("a"), None, 0, GAP, URG, true, 0.0),
            Decision::Skip("当前账号已是最紧迫账号".to_string()),
            "已是目标时不会走到门控，也就不会按门控文案提示"
        );
        assert_eq!(
            decide_target(&already_target, Some("a"), None, 0, GAP, URG, false, 0.0),
            Decision::Skip("当前账号已是最紧迫账号".to_string())
        );
    }

    /// AC7 的判定本身：用真实决策链验证「放开门控后得 Switch 才提示」。
    #[test]
    fn prompt_only_when_releasing_the_gate_would_switch() {
        let now = now_ms();
        let run = |candidates: &[Candidate], gated: bool| {
            decide_target(candidates, Some("a"), None, 0, GAP, URG, gated, 0.0)
        };

        // 当前账号 3 天后到期、另一账号 1 天后到期 + 有存活会话 → 提示目标 b。
        let expiring = vec![
            cand("a", Some(now + 3 * DAY_MS), 100.0, true),
            cand("b", Some(now + DAY_MS), 50.0, true),
        ];
        assert_eq!(
            run(&expiring, true),
            Decision::Skip(SKIP_LIVE_SESSION_REASON.to_string())
        );
        assert_eq!(
            deferred_prompt_target(SKIP_LIVE_SESSION_REASON, || run(&expiring, false)).as_deref(),
            Some("b"),
            "除门控外本来会切换 → 提示"
        );

        // 两个账号到期接近（差异未达 min_gap_hours）→ 真实原因仍是门控，放开也不切 → 不提示。
        let close_expiry = vec![
            cand("a", Some(now + DAY_MS), 50.0, true),
            cand("b", Some(now + 21 * HOUR_MS), 70.0, true),
        ];
        assert_eq!(
            run(&close_expiry, true),
            Decision::Skip(SKIP_LIVE_SESSION_REASON.to_string())
        );
        assert_eq!(
            deferred_prompt_target(SKIP_LIVE_SESSION_REASON, || run(&close_expiry, false)),
            None,
            "差异未达阈值 → 不提示"
        );

        // 真实原因不是门控时不该重跑决策链（重跑不免费，而且结论无关）。
        let mut replayed = false;
        assert_eq!(
            deferred_prompt_target("处于切换冷却期", || {
                replayed = true;
                Decision::Switch("b".to_string())
            }),
            None
        );
        assert!(!replayed, "非门控原因不得重跑决策链");
    }

    /// 提示文案：唯一构造点，标题固定，且不得写成"正在使用中"（会话可能是闲置但存活）。
    #[test]
    fn deferred_notify_text_is_built_in_one_place() {
        let notify = rotate_deferred_notify("账号B", Priority::Urgent, Some(1));
        assert_eq!(notify["title"], json!("workbuddy-switch"));
        assert_eq!(
            notify["body"],
            json!("「账号B」的积分 1 天后到期，但检测到有 CodeBuddy CLI 会话在运行；重启 CLI 后新账号才会生效。")
        );
        assert!(
            !notify["body"].as_str().unwrap().contains("正在使用中"),
            "会话可能是闲置但存活"
        );
        // 到期时刻未知（目标没有 soonestExpireAt）时不谎报天数。
        assert_eq!(
            rotate_deferred_notify("B", Priority::Urgent, None)["body"],
            json!("「B」的积分即将到期，但检测到有 CodeBuddy CLI 会话在运行；重启 CLI 后新账号才会生效。")
        );
    }

    #[test]
    fn remaining_days_round_up_and_never_report_zero() {
        let now = 1_800_000_000_000;
        assert_eq!(remaining_days_until(now + DAY_MS, now), 1);
        assert_eq!(remaining_days_until(now + DAY_MS + 1, now), 2);
        assert_eq!(remaining_days_until(now + 1, now), 1, "不足一天按一天算");
        assert_eq!(
            remaining_days_until(now - 5 * DAY_MS, now),
            1,
            "已过期也不报 0 天"
        );
    }

    #[test]
    fn skips_when_target_low_remaining() {
        let now = now_ms();
        let candidates = vec![
            cand("a", Some(now + 30 * 24 * 3_600_000), 100.0, true),
            cand("b", Some(now + 24 * 3_600_000), 10.0, true),
        ];
        // 目标剩余 10 < 阈值 30 → 不值得切
        assert_eq!(
            decide_target(&candidates, Some("a"), None, 0, GAP, URG, false, 30.0),
            Decision::Skip("目标账号剩余积分不足（10，阈值 30），不值得切换".to_string())
        );
        // 阈值 5：目标剩余 10 达标 → 切
        assert_eq!(
            decide_target(&candidates, Some("a"), None, 0, GAP, URG, false, 5.0),
            Decision::Switch("b".to_string())
        );
    }
}
