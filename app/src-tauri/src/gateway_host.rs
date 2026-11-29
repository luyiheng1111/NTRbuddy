//! 模型网关的桌面宿主：管理 CodeBuddy Code headless CLI API 适配器。
//!
//! 通过官方 `codebuddy -p` 非交互 CLI 接入 CodeBuddy；不会启动 CodeBuddy IDE。
//!
//! **安全边界**：只绑定回环地址，绝不绑 `0.0.0.0`。

use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tauri::AppHandle;
use wb_switch_core::modules::gateway;

/// 当前监听任务：`None` 表示未运行。
struct Running {
    port: u16,
    child: Child,
}

fn terminate_child(child: &mut Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 全局网关状态：共享的 `GatewayState` + 当前监听任务。
pub struct GatewayHost {
    state: Arc<gateway::GatewayState>,
    running: Mutex<Option<Running>>,
}

impl GatewayHost {
    fn new() -> Self {
        Self {
            state: gateway::GatewayState::new(),
            running: Mutex::new(None),
        }
    }

    /// 启动 headless CLI 适配器（幂等：已在同一端口运行则直接返回）。
    fn start(&self, port: u16) -> Result<(), String> {
        let mut running = self.running.lock().unwrap();
        if let Some(current) = running.as_mut() {
            if current.port == port && current.child.try_wait().ok().flatten().is_none() {
                return Ok(());
            }
        }
        // 端口变了 / 重启：先停旧的
        if let Some(mut old) = running.take() {
            terminate_child(&mut old.child);
        }
        let config_dir = gateway::config_path()
            .parent()
            .ok_or_else(|| "无法确定网关配置目录".to_string())?
            .to_path_buf();
        std::fs::create_dir_all(&config_dir).map_err(|e| format!("创建网关目录失败：{e}"))?;
        let adapter = config_dir.join("codebuddy-headless-openai-gateway.mjs");
        let embedded = include_str!("../../../tools/codebuddy-headless-openai-gateway.mjs");
        if std::fs::read_to_string(&adapter).map(|s| s != embedded).unwrap_or(true) {
            std::fs::write(&adapter, embedded).map_err(|e| format!("写入 headless 适配器失败：{e}"))?;
        }
        let workspace = std::env::var("CODEBUDDY_HEADLESS_WORKSPACE")
            .ok().filter(|path| !path.trim().is_empty())
            .unwrap_or_else(|| config_dir.join("workspace").to_string_lossy().into_owned());
        std::fs::create_dir_all(&workspace).map_err(|e| format!("创建 CodeBuddy 工作区失败：{e}"))?;
        let mut path_entries = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
        if let Ok(home) = std::env::var("HOME") {
            path_entries.push(std::path::PathBuf::from(&home).join(".codebuddy/bin"));
            path_entries.push(std::path::PathBuf::from(&home).join(".local/bin"));
        }
        path_entries.push("/opt/homebrew/bin".into());
        path_entries.push("/usr/local/bin".into());
        let search_path = std::env::join_paths(path_entries).map_err(|e| format!("构造 CodeBuddy PATH 失败：{e}"))?;
        let cfg = gateway::load_config();
        let cli = std::env::var("CODEBUDDY_HEADLESS_COMMAND").unwrap_or_else(|_| "codebuddy".into());
        let mut child = Command::new("node")
            .arg(&adapter)
            .current_dir(&workspace)
            .env("ACP_OPENAI_PORT", port.to_string())
            .env("ACP_OPENAI_DEFAULT_MODEL", &cfg.default_model)
            .env("CODEBUDDY_HEADLESS_WORKSPACE", &workspace)
            .env("CODEBUDDY_GATEWAY_LOG_DIR", config_dir.join("gateway-logs"))
            .env("CODEBUDDY_HEADLESS_COMMAND", cli)
            .env("PATH", search_path)
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().map_err(|e| format!("启动 headless 网关失败（需要可用的 node）：{e}"))?;
        if let Some(mut out) = child.stdout.take() {
            thread::spawn(move || { let mut b = [0; 1024]; while let Ok(n) = out.read(&mut b) { if n == 0 { break; } let _ = std::io::stdout().write_all(&b[..n]); } });
        }
        if let Some(mut err) = child.stderr.take() {
            thread::spawn(move || { let mut b = [0; 1024]; while let Ok(n) = err.read(&mut b) { if n == 0 { break; } let _ = std::io::stderr().write_all(&b[..n]); } });
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(status) = child.try_wait().map_err(|e| format!("读取 headless 网关进程状态失败：{e}"))? {
                return Err(format!("headless 网关启动失败（进程退出：{status}）；请确认已安装并登录 CodeBuddy Code CLI（codebuddy）"));
            }
            if let Ok(mut stream) = std::net::TcpStream::connect_timeout(
                &format!("127.0.0.1:{port}").parse().map_err(|e| format!("网关地址无效：{e}"))?,
                Duration::from_millis(100),
            ) {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = stream.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
                let mut response = String::new();
                let _ = stream.read_to_string(&mut response);
                if response.contains("codebuddy-headless-openai") { break; }
            }
            if Instant::now() >= deadline {
                let _ = child.kill(); let _ = child.wait();
                return Err(format!("headless 网关启动超时：127.0.0.1:{port} 未开始监听"));
            }
            thread::sleep(Duration::from_millis(50));
        }
        *running = Some(Running { port, child });
        Ok(())
    }

    fn stop(&self) {
        if let Some(mut current) = self.running.lock().unwrap().take() {
            terminate_child(&mut current.child);
        }
    }

    fn is_running(&self) -> Option<u16> {
        let mut running = self.running.lock().unwrap();
        let exited = running
            .as_mut()
            .is_some_and(|r| r.child.try_wait().ok().flatten().is_some());
        if exited {
            *running = None;
        }
        let port = running.as_ref().map(|r| r.port);
        drop(running);
        if exited {
            if let Err(error) = self.state.save_config(&json!({"enabled": false})) {
                eprintln!("[gateway] 同步意外退出状态失败: {error}");
            }
        }
        port
    }
}

static HOST: std::sync::OnceLock<GatewayHost> = std::sync::OnceLock::new();

fn host() -> &'static GatewayHost {
    HOST.get_or_init(GatewayHost::new)
}

pub fn shutdown() {
    host().stop();
}

/// 应用启动时调用：按配置决定是否自动起网关。
pub fn bootstrap(_app: &AppHandle) {
    let cfg = gateway::load_config();
    if cfg.enabled {
        if let Err(error) = host().start(cfg.port) {
            eprintln!("[gateway] 自动启动失败: {error}");
            if let Err(save_error) = host().state.save_config(&json!({"enabled": false})) {
                eprintln!("[gateway] 重置自动启动状态失败: {save_error}");
            }
        }
    }
}

/// 托盘 / 前端共用：切换网关开关。
pub fn set_enabled(enabled: bool) -> Result<Value, String> {
    let next = gateway::load_config();
    if enabled {
        host().state.save_config(&json!({"enabled": true}))?;
        if let Err(error) = host().start(next.port) {
            if let Err(save_error) = host().state.save_config(&json!({"enabled": false})) {
                eprintln!("[gateway] 启动失败后重置开关状态失败: {save_error}");
            }
            return Err(error);
        }
    } else {
        host().state.save_config(&json!({"enabled": false}))?;
        host().stop();
    }
    Ok(json!({"ok": true, "enabled": enabled, "port": next.port}))
}

/* ------------------------------------------------------------ Tauri 命令 */

/// 网关概览（对应 Node 版 `GET /api/overview`）。
#[tauri::command]
pub fn gateway_overview() -> Value {
    let mut snapshot = host().state.overview();
    match host().is_running() {
        Some(port) => {
            snapshot["running"] = json!(true);
            snapshot["port"] = json!(port);
        }
        None => snapshot["running"] = json!(false),
    }
    snapshot
}

/// 最近请求日志（对应 `GET /api/logs`）。
#[tauri::command]
pub fn gateway_logs() -> Value {
    host().state.logs()
}

/// CodeBuddy Code CLI 提供的模型目录。
#[tauri::command]
pub async fn gateway_models() -> Result<Value, String> {
    let port = host().is_running().ok_or_else(|| "模型网关未运行".to_string())?;
    let client = host().state.client.lock().unwrap().clone();
    let response = client
        .get(format!("http://127.0.0.1:{port}/v1/models"))
        .send()
        .await
        .map_err(|e| format!("读取 CodeBuddy 模型列表失败：{e}"))?;
    let status = response.status();
    let body: Value = response.json().await.map_err(|e| format!("解析 CodeBuddy 模型列表失败：{e}"))?;
    if !status.is_success() {
        return Err(body["error"]["message"].as_str().unwrap_or("CodeBuddy 模型列表请求失败").to_string());
    }
    Ok(body)
}

/// 保存配置（对应 `POST /api/config`）。改端口会重启监听。
#[tauri::command]
pub fn gateway_save_config(patch: Value) -> Result<Value, String> {
    let before = gateway::load_config();
    let result = host().state.save_config(&patch)?;
    let after = gateway::load_config();

    if after.port != before.port || after.default_model != before.default_model {
        host().stop();
        if after.enabled {
            host().start(after.port)?;
        }
    } else if after.enabled != before.enabled {
        if after.enabled {
            host().start(after.port)?;
        } else {
            host().stop();
        }
    }
    Ok(result)
}

/// 测速 / 探活（对应 `POST /api/probe`）。
#[tauri::command]
pub async fn gateway_probe(model: Option<String>) -> Value {
    host().state.probe(model.as_deref()).await
}

/// 开关网关。
#[tauri::command]
pub fn gateway_set_enabled(enabled: bool) -> Result<Value, String> {
    set_enabled(enabled)
}

/// 网关状态摘要（前端侧栏 / 首屏用）。
#[tauri::command]
pub fn gateway_status() -> Value {
    let cfg = gateway::load_config();
    let running_port = host().is_running();
    let port = running_port.unwrap_or(cfg.port);
    json!({
        "enabled": cfg.enabled,
        "running": running_port.is_some(),
        "port": port,
        "configuredPort": cfg.port,
        "url": format!("http://127.0.0.1:{port}"),
        "defaultModel": cfg.default_model,
    })
}
