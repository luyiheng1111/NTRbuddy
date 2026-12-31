//! 自动更新：检查公开 GitHub Releases 版本 + 更新源配置。
//!
//! 优先读取正式发布页的跳转标签，网络不支持时回退到公开 Release API。
//! 版本检测不依赖签名清单。仅在有新版或发布页不可用时探测 Tauri 更新清单。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::timeout;

use crate::modules::config::{
    atomic_write, http_request_raw, http_request_with_proxy, now_secs, store_dir,
};

/// 应用当前版本（来自 Cargo.toml package.version）。
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const GITHUB_OWNER: &str = "luyiheng1111";
pub const GITHUB_REPO: &str = "NTRbuddy";

pub const CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
const CACHE_TTL_SECS: i64 = CHECK_INTERVAL.as_secs() as i64;
const SOURCE_TIMEOUT: Duration = Duration::from_secs(8);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(5);

/// 进程级内存缓存，只缓存 ok=true 的结果；失败不写缓存。
struct CachedCheck {
    checked_at: i64,
    value: Value,
}

impl CachedCheck {
    fn usable_at(&self, now: i64, force: bool) -> bool {
        !force && (0..CACHE_TTL_SECS).contains(&(now - self.checked_at))
    }
}

static CACHE: Mutex<Option<CachedCheck>> = Mutex::new(None);

pub fn github_config_file() -> PathBuf {
    store_dir().join("github_config.json")
}

/// 旧配置没有开关，升级后默认开启。
pub fn auto_check_enabled(config: &Value) -> bool {
    config
        .get("autoCheck")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// 读取更新源配置（兼容旧配置文件，但永不返回 token）。
pub fn load_github_config() -> Value {
    let mut owner = GITHUB_OWNER.to_string();
    let mut repo = GITHUB_REPO.to_string();
    let mut proxy = String::new();
    let mut auto_check = true;
    let f = github_config_file();
    let mut should_normalize = false;
    if f.exists() {
        if let Ok(text) = std::fs::read_to_string(&f) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                auto_check = auto_check_enabled(&v);
                if let Some(value) = v.get("owner").and_then(|v| v.as_str()) {
                    if !value.trim().is_empty() {
                        owner = value.to_string();
                    }
                }
                if let Some(value) = v.get("repo").and_then(|v| v.as_str()) {
                    if !value.trim().is_empty() {
                        repo = value.to_string();
                    }
                }
                if let Some(value) = v.get("proxy").and_then(|v| v.as_str()) {
                    proxy = value.trim().to_string();
                }
                should_normalize = v.get("token").is_some();
            }
        }
    }
    // 迁移旧版默认更新源，保留用户自定义仓库及代理设置。
    if (owner.eq_ignore_ascii_case("changexbc")
        && (repo.eq_ignore_ascii_case("wb-switch")
            || repo.eq_ignore_ascii_case("workbuddy-switch")))
        || (owner.eq_ignore_ascii_case("lyh") && repo.eq_ignore_ascii_case("codebuddy-ntr"))
    {
        owner = GITHUB_OWNER.to_string();
        repo = GITHUB_REPO.to_string();
        should_normalize = true;
    }
    let normalized = json!({"owner": owner, "repo": repo, "proxy": proxy, "autoCheck": auto_check});
    if should_normalize {
        let _ = atomic_write(
            &f,
            &serde_json::to_string_pretty(&normalized).unwrap_or_default(),
        );
    }
    normalized
}

/// 保存更新源配置；公开仓库不需要也不保存 GitHub token。
pub fn save_github_config(cfg: &Value) -> std::io::Result<()> {
    let owner = cfg
        .get("owner")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(GITHUB_OWNER);
    let repo = cfg
        .get("repo")
        .and_then(|v| v.as_str())
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(GITHUB_REPO);
    let proxy = cfg
        .get("proxy")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let clean =
        json!({"owner": owner, "repo": repo, "proxy": proxy, "autoCheck": auto_check_enabled(cfg)});
    std::fs::create_dir_all(store_dir())?;
    atomic_write(
        &github_config_file(),
        &serde_json::to_string_pretty(&clean).unwrap_or_default(),
    )?;
    *CACHE.lock().unwrap() = None;
    Ok(())
}

fn version_tuple(v: &str) -> Vec<i64> {
    let core = v.split_once('-').map_or(v, |(version, _)| version);
    core.trim_start_matches('v')
        .split('.')
        .filter_map(|x| x.parse::<i64>().ok())
        .collect()
}

/// 版本比较：a > b 返回 1，a < b 返回 -1，相等返回 0。
pub fn compare_versions(a: &str, b: &str) -> i64 {
    let ta = version_tuple(a);
    let tb = version_tuple(b);
    for i in 0..ta.len().max(tb.len()) {
        let x = ta.get(i).copied().unwrap_or(0);
        let y = tb.get(i).copied().unwrap_or(0);
        if x != y {
            return if x > y { 1 } else { -1 };
        }
    }
    // 同一版本的正式发布优先于预览包，避免将 rc 序号当成补丁号。
    i64::from(b.contains('-')) - i64::from(a.contains('-'))
}

/// updater manifest 候选 URL（按优先级）。
///
/// 1. 合并后的 `latest.json`（含各平台）；
/// 2. 与 Tauri 配置一致的 `latest-<target>-<arch>.json`；
/// 3. 兼容旧构建的 `latest-macos-<arch>.json`，仅用于发现版本。
pub fn updater_manifest_urls(owner: &str, repo: &str, os: &str, arch: &str) -> Vec<String> {
    let os_slug = match os {
        "macos" | "darwin" => "darwin",
        other => other,
    };
    let mut urls = vec![format!(
        "https://github.com/{owner}/{repo}/releases/latest/download/latest.json"
    )];
    urls.push(format!(
        "https://github.com/{owner}/{repo}/releases/latest/download/latest-{os_slug}-{arch}.json"
    ));
    urls.push(format!(
        "https://github.com/{owner}/{repo}/releases/latest/download/latest-macos-{arch}.json"
    ));
    urls
}

/// 仅识别本项目正式发布的数字版本。测试标签和跳转到登录页不参与版本比较。
fn stable_version(tag: &str) -> Option<&str> {
    let tag = tag.trim();
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = version.split('.');
    for _ in 0..3 {
        let part = parts.next()?;
        if !part.bytes().all(|b| b.is_ascii_digit()) || part.parse::<u32>().is_err() {
            return None;
        }
    }
    parts.next().is_none().then_some(version)
}

/// 仅决定升级入口。真正的签名校验由 Tauri 下载时执行。
fn has_install_package(manifest: &Value, latest: &str, os: &str, arch: &str) -> bool {
    if manifest
        .get("version")
        .and_then(Value::as_str)
        .and_then(stable_version)
        != Some(latest)
    {
        return false;
    }
    let platform = if os == "macos" { "darwin" } else { os };
    let key = format!("{platform}-{arch}");
    let package = match manifest.get("platforms") {
        None => manifest,
        Some(platforms) => {
            let bundle = match os {
                "windows" => "nsis",
                "macos" => "app",
                _ => "appimage",
            };
            let Some(entry) = platforms
                .get(format!("{key}-{bundle}"))
                .or_else(|| platforms.get(&key))
            else {
                return false;
            };
            entry
        }
    };
    package
        .get("signature")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        && package
            .get("url")
            .and_then(Value::as_str)
            .and_then(|s| reqwest::Url::parse(s).ok())
            .is_some_and(|url| url.scheme() == "https" && url.host().is_some())
}

/// 探测当前系统能使用的 updater manifest。
async fn fetch_manifest_version(
    owner: &str,
    repo: &str,
    proxy: Option<&str>,
) -> Result<Value, String> {
    let mut headers = HashMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("User-Agent".to_string(), "wb-switch".to_string());
    let mut last_err = "更新清单解析失败".to_string();
    for url in updater_manifest_urls(owner, repo, std::env::consts::OS, std::env::consts::ARCH) {
        let resp = http_request_with_proxy(&url, "GET", None, Some(&headers), proxy).await;
        let version = resp.get("version").and_then(|v| v.as_str()).unwrap_or("");
        if stable_version(version).is_some() {
            // 兼容清单不在 Tauri 的安装端点内。合并清单也必须指明适用平台。
            if url.contains("/latest-macos-")
                || (url.ends_with("/latest.json") && resp.get("platforms").is_none())
            {
                return Ok(json!({ "version": version }));
            }
            return Ok(resp);
        }
        last_err = resp
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("更新清单解析失败")
            .to_string();
    }
    Err(last_err)
}

/// 请求 `/releases/latest`，读 302 `Location` 头（形如
/// `.../releases/tag/v0.1.13`）解析 tag。不跟随重定向，避免拉到 HTML 页面。
/// 成功返回 tag，失败返回可读错误 + code（状态码或 -1）。
async fn fetch_latest_tag(
    owner: &str,
    repo: &str,
    proxy: Option<&str>,
) -> Result<String, (String, i64)> {
    let url = format!("https://github.com/{owner}/{repo}/releases/latest");
    let mut headers = HashMap::new();
    headers.insert("Accept".to_string(), "text/html".to_string());
    headers.insert("User-Agent".to_string(), "wb-switch".to_string());
    let (status, resp_headers, body) =
        http_request_raw(&url, "GET", None, Some(&headers), proxy, false).await;

    if status == 0 {
        let msg = if body.trim().is_empty() {
            "网络请求失败".to_string()
        } else {
            body
        };
        return Err((msg, -1));
    }
    if status == 404 {
        // 无正式 release 或仓库不存在。
        return Err(("未找到可用的发布版本".to_string(), 404));
    }
    let location = resp_headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
        .map(|(_, v)| v.clone());
    let location = match location {
        Some(location) => location,
        None => {
            return Err((
                format!("无法获取发布页跳转地址（HTTP {status}）"),
                status as i64,
            ))
        }
    };
    let tag = location.rsplit('/').next().unwrap_or("").trim().to_string();
    if !(300..400).contains(&status)
        || stable_version(&tag).is_none()
        || !location.contains("/releases/tag/")
    {
        return Err(("无法解析发布版本标签".to_string(), -1));
    }
    Ok(tag)
}

async fn latest_release_tag(
    owner: &str,
    repo: &str,
    proxy: Option<&str>,
) -> Result<String, (String, i64)> {
    let failure = match timeout(SOURCE_TIMEOUT, fetch_latest_tag(owner, repo, proxy)).await {
        Ok(Ok(tag)) => return Ok(tag),
        Ok(Err(error)) => error,
        Err(_) => ("连接 GitHub 发布页超时".into(), -1),
    };
    // 部分代理会自行跟随跳转或移除 Location，此时改查公开 API。
    let url = format!("https://api.github.com/repos/{owner}/{repo}/releases/latest");
    let headers = HashMap::from([("User-Agent".to_owned(), "NTRbuddy".to_owned())]);
    let result = timeout(
        SOURCE_TIMEOUT,
        http_request_with_proxy(&url, "GET", None, Some(&headers), proxy),
    )
    .await;
    result
        .ok()
        .as_ref()
        .and_then(api_release_tag)
        .map(str::to_owned)
        .ok_or(failure)
}

fn api_release_tag(release: &Value) -> Option<&str> {
    let tag = release.get("tag_name")?.as_str()?;
    (stable_version(tag).is_some() && release["draft"] != true && release["prerelease"] != true)
        .then_some(tag)
}

/// 只有普通安装包也应提示新版，不能让缺失或过期的清单遮蔽最新发行版。
fn release_info(
    tag: &str,
    manifest: Option<&Value>,
    owner: &str,
    repo: &str,
    current: &str,
) -> Value {
    let Some(latest) = stable_version(tag) else {
        return json!({"ok": false, "error": "无法解析发布版本标签"});
    };
    let has_update = compare_versions(latest, current) > 0;
    let matching =
        manifest.filter(|m| m["version"].as_str().and_then(stable_version) == Some(latest));
    let can_install = has_update
        && owner.eq_ignore_ascii_case(GITHUB_OWNER)
        && repo.eq_ignore_ascii_case(GITHUB_REPO)
        && matching.is_some_and(|m| {
            has_install_package(m, latest, std::env::consts::OS, std::env::consts::ARCH)
        });
    json!({
        "ok": true, "current": current, "latest": latest, "latestTag": tag,
        "hasUpdate": has_update, "canInstall": can_install,
        "releaseName": matching.and_then(|m| m["name"].as_str()).unwrap_or(tag),
        "releaseUrl": format!("https://github.com/{owner}/{repo}/releases/latest"),
        "publishedAt": matching.and_then(|m| m["pub_date"].as_str()),
        "checkedAt": now_secs(),
    })
}

/// 仅缓存成功结果，手动检查与桌面端定时检查均绕过缓存。
pub async fn update_check(proxy: Option<&str>, force: bool) -> Value {
    if let Some(cached) = CACHE.lock().unwrap().as_ref() {
        if cached.usable_at(now_secs(), force) {
            return cached.value.clone();
        }
    }
    let cfg = load_github_config();
    let owner = cfg["owner"].as_str().unwrap_or(GITHUB_OWNER);
    let repo = cfg["repo"].as_str().unwrap_or(GITHUB_REPO);
    let proxy = proxy.or_else(|| cfg["proxy"].as_str().filter(|s| !s.is_empty()));
    let release = latest_release_tag(owner, repo, proxy).await;
    let need_manifest = match &release {
        Ok(tag) => compare_versions(tag, APP_VERSION) > 0,
        Err(_) => true,
    };
    let manifest = if need_manifest {
        timeout(MANIFEST_TIMEOUT, fetch_manifest_version(owner, repo, proxy))
            .await
            .ok()
            .and_then(Result::ok)
    } else {
        None
    };
    let tag = match release {
        Ok(tag) => tag,
        Err((msg, code)) => match manifest
            .as_ref()
            .and_then(|m| m["version"].as_str())
            .and_then(stable_version)
        {
            Some(version) => format!("v{version}"),
            None => {
                return json!({
                    "ok": false, "error": msg, "message": format!("{msg}（code={code}）"),
                    "releaseUrl": format!("https://github.com/{owner}/{repo}/releases/latest"),
                })
            }
        },
    };
    let value = release_info(&tag, manifest.as_ref(), owner, repo, APP_VERSION);
    if value["ok"] == true {
        *CACHE.lock().unwrap() = Some(CachedCheck {
            checked_at: now_secs(),
            value: value.clone(),
        });
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_automatic_check_must_not_reuse_an_older_poll() {
        let cached = CachedCheck {
            checked_at: 100,
            value: json!({ "ok": true }),
        };
        assert!(cached.usable_at(101, false));
        assert!(!cached.usable_at(101, true));
        assert!(!cached.usable_at(100 + 30 * 60, false));
        assert!(!cached.usable_at(99, false));
    }

    #[test]
    fn auto_check_defaults_on_for_existing_configs_and_respects_opt_out() {
        assert!(auto_check_enabled(&json!({ "proxy": "" })));
        assert!(auto_check_enabled(&json!({ "autoCheck": true })));
        assert!(!auto_check_enabled(&json!({ "autoCheck": false })));
    }

    #[test]
    fn installer_only_release_is_visible_but_does_not_offer_in_app_installation() {
        let info = release_info("v0.1.74", None, GITHUB_OWNER, GITHUB_REPO, "0.1.73");
        assert_eq!(info["ok"], true);
        assert_eq!(info["latest"], "0.1.74");
        assert_eq!(info["hasUpdate"], true);
        assert_eq!(info["canInstall"], false);
        assert_eq!(
            info["releaseUrl"],
            "https://github.com/luyiheng1111/NTRbuddy/releases/latest"
        );
        for tag in ["0.1.73", "v0.1.72"] {
            let result = release_info(tag, None, GITHUB_OWNER, GITHUB_REPO, "0.1.73");
            assert_eq!(result["hasUpdate"], false);
            assert_eq!(result["canInstall"], false);
        }
    }

    #[test]
    fn installation_requires_a_signature_and_the_matching_platform_and_version() {
        let mut manifest = json!({"version": "0.1.74", "platforms": {
            "windows-x86_64-nsis": {"signature": "signed", "url": "https://example.test/setup.exe"},
            "darwin-aarch64": {"signature": "signed", "url": "https://example.test/update.tar.gz"},
        }});
        assert!(has_install_package(
            &manifest, "0.1.74", "windows", "x86_64"
        ));
        assert!(has_install_package(&manifest, "0.1.74", "macos", "aarch64"));
        assert!(!has_install_package(
            &manifest, "0.1.74", "windows", "aarch64"
        ));
        assert!(!has_install_package(
            &manifest, "0.1.75", "macos", "aarch64"
        ));
        manifest["platforms"]["darwin-aarch64"]["signature"] = json!(" ");
        assert!(!has_install_package(
            &manifest, "0.1.74", "macos", "aarch64"
        ));
        manifest["platforms"]["windows-x86_64-nsis"]["url"] =
            json!("http://example.test/setup.exe");
        assert!(!has_install_package(
            &manifest, "0.1.74", "windows", "x86_64"
        ));
        let stale = release_info(
            "v0.1.75",
            Some(&manifest),
            GITHUB_OWNER,
            GITHUB_REPO,
            "0.1.73",
        );
        assert_eq!(stale["latest"], "0.1.75");
        assert_eq!(stale["hasUpdate"], true);
        assert_eq!(stale["canInstall"], false);
    }

    #[test]
    fn invalid_release_tags_are_never_announced() {
        assert_eq!(
            api_release_tag(&json!({"tag_name": "v0.1.74"})),
            Some("v0.1.74")
        );
        assert!(api_release_tag(&json!({"tag_name": "v0.1.74", "draft": true})).is_none());
        assert!(api_release_tag(&json!({"tag_name": "v0.1.74", "prerelease": true})).is_none());
        for tag in [
            "",
            "v1",
            "1.2",
            "v1.2.3.4",
            "v1.2.3-beta.2",
            "v1.2.3+build",
            "login",
        ] {
            assert!(stable_version(tag).is_none());
            assert_eq!(
                release_info(tag, None, GITHUB_OWNER, GITHUB_REPO, "0.1.73")["ok"],
                false
            );
        }
    }

    #[test]
    fn updater_manifest_urls_macos_uses_tauri_target_before_legacy_fallback() {
        let urls = updater_manifest_urls(GITHUB_OWNER, GITHUB_REPO, "macos", "aarch64");
        assert_eq!(
            urls,
            vec![
                "https://github.com/luyiheng1111/NTRbuddy/releases/latest/download/latest.json",
                "https://github.com/luyiheng1111/NTRbuddy/releases/latest/download/latest-darwin-aarch64.json",
                "https://github.com/luyiheng1111/NTRbuddy/releases/latest/download/latest-macos-aarch64.json",
            ]
        );
    }

    #[test]
    fn updater_manifest_urls_windows_keeps_macos_compat() {
        let urls = updater_manifest_urls(GITHUB_OWNER, GITHUB_REPO, "windows", "x86_64");
        assert_eq!(
            urls,
            vec![
                "https://github.com/luyiheng1111/NTRbuddy/releases/latest/download/latest.json",
                "https://github.com/luyiheng1111/NTRbuddy/releases/latest/download/latest-windows-x86_64.json",
                "https://github.com/luyiheng1111/NTRbuddy/releases/latest/download/latest-macos-x86_64.json",
            ]
        );
    }

    #[test]
    fn compare_versions_orders_semver() {
        assert_eq!(compare_versions("0.1.18", "0.1.18"), 0);
        assert_eq!(compare_versions("0.1.19", "0.1.18"), 1);
        assert_eq!(compare_versions("v0.1.17", "0.1.18"), -1);
    }
}
