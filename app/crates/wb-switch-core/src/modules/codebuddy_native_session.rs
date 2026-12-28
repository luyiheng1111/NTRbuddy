//! WorkBuddy Code（原 CodeBuddy IDE）5.x 原生对话迁移。
//!
//! 5.x 对话不在旧 IDE 扩展的 `history/<workspaceHash>` 树中，而在
//! `~/.codebuddy/codebuddy.db` 与 `projects/<workspace>/<sessionId>.jsonl`。
//! 这里按客户端的 workspace 压缩规则定位会话，复制 JSONL 与 sidecar（包括组员记录），
//! 并在目标账号名下创建新的会话目录项。旧格式由 `vscode_session` 继续处理。

use rusqlite::{backup::{Backup, StepResult}, types::Value as SqlValue, Connection};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::modules::{account, codebuddy_cli, config::{backup_dir, utc_iso}, session::{SessionPaths, SyncSelection}, session_link::{self, BaselineState, ContentSnapshot, ContentState, LinkGroup, LinkMember, MemberState, NormalizedContent, PreviewBinding, PreviewMemberBinding, StoreState, SyncDecision, SyncMode, SyncVerdict, NORMALIZATION_VERSION, SESSION_ID_MARKER}, variant::WbVariant};

const DB_NAME: &str = "codebuddy.db";
const DB_BACKUP_TIMEOUT: Duration = Duration::from_secs(10);
const DB_BACKUP_PAGES_PER_STEP: i32 = 128;

mod history;
use history::{ide_path, HistoryLocator};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeCopyItem {
    pub conversation_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ConversationMeta {
    workspace: String,
    title: String,
    custom_title: Option<String>,
    last_message_at: i64,
}

impl ConversationMeta {
    fn display_title(&self) -> &str {
        self.custom_title.as_deref().map(str::trim).filter(|value| !value.is_empty())
            .unwrap_or(&self.title)
    }
}

fn codebuddy_home() -> Option<PathBuf> {
    std::env::var_os("CODEBUDDY_CONFIG_DIR")
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".codebuddy")))
}

fn project_id(workspace: &str) -> String {
    let normalized = ide_path(workspace).replace(['/', '\\', ':'], "-")
        .trim_matches('-').split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if normalized.len() <= 255 { return normalized; }
    let mut prefix = String::new();
    for ch in normalized.chars() {
        if prefix.len() + ch.len_utf8() > 180 { break; }
        prefix.push(ch);
    }
    format!("{}-{}", prefix, djb2_base36(normalized.as_bytes()))
}

fn djb2_base36(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(*b));
    radix36(hash)
}

fn radix36(mut value: u32) -> String {
    if value == 0 { return "0".into(); }
    let mut out = Vec::new();
    while value > 0 {
        let digit = (value % 36) as u8;
        out.push(if digit < 10 { b'0' + digit } else { b'a' + digit - 10 });
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn safe_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 列出当前 IDE 登录账号名下的 CodeBuddy 5.x 对话。
pub fn list_sessions(uid: &str) -> Value {
    let Some(home) = codebuddy_home() else {
        return json!({"sourceUid":uid, "dataRoot":null, "sessions":[], "notice":"无法定位 5.x 原生会话目录"});
    };
    list_sessions_in(&home, uid).unwrap_or_else(|reason| {
        json!({"sourceUid":uid, "dataRoot":home.to_string_lossy(), "sessions":[], "notice":reason})
    })
}

fn list_sessions_in(home: &Path, uid: &str) -> Result<Value, String> {
    let path = home.join(DB_NAME);
    if matches!(path.try_exists(), Ok(false)) {
        return Err(
            "没有找到 5.x 原生会话数据库 codebuddy.db，请检查 WorkBuddy Code 的数据目录。".into(),
        );
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("无法打开 5.x 原生会话数据库，{e}"))?;
    read_sessions(&conn, home, uid)
}

fn read_sessions(conn: &Connection, home: &Path, uid: &str) -> Result<Value, String> {
    let columns = table_columns(conn)?;
    for name in [
        "id",
        "user_id",
        "workspace",
        "title",
        "last_message_at",
        "deleted_at",
    ] {
        if !columns.iter().any(|c| c == name) {
            return Err(format!(
                "5.x 原生会话数据库结构不兼容，conversations 表缺少 {name} 字段。"
            ));
        }
    }
    let title_expr = if columns.iter().any(|column| column == "custom_title") {
        "COALESCE(NULLIF(TRIM(custom_title), ''), title)"
    } else {
        "title"
    };
    let has = |name: &str| columns.iter().any(|c| c == name);
    let kind_expr = if has("type") {
        "COALESCE(type, '')"
    } else {
        "''"
    };
    // 5.1 indexes both empty, never-used workspaces and 4.x history awaiting
    // conversion. Neither should produce a missing-transcript warning. A real
    // nonempty JSONL always wins, even before the IDE generates a title.
    let draft = if has("status") && has("created_at") {
        "status = 'Pending' AND created_at = last_message_at"
    } else {
        "0"
    };
    let legacy = if has("runtime_provider") {
        "runtime_provider = 'codebuddy-ide-4'"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT id, workspace, {title_expr}, last_message_at, {kind_expr}, \
        COALESCE(({draft}), 0), COALESCE(({legacy}), 0) \
        FROM conversations WHERE user_id = ?1 AND deleted_at IS NULL ORDER BY last_message_at DESC"
    );
    let db_error = |e| format!("读取 5.x 原生会话索引失败，{e}");
    let mut query = conn.prepare(&sql).map_err(db_error)?;
    let mut rows = query.query([uid]).map_err(db_error)?;
    let mut sessions = Vec::new();
    let mut locator = HistoryLocator::new(home);
    let mut skipped = 0;
    let mut issue = None;
    while let Some(row) = rows.next().map_err(db_error)? {
        let (Ok(id), Ok(workspace), Ok(title), Ok(updated_at), Ok(kind)) = (
            row.get::<_, String>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
            row.get::<_, i64>(3),
            row.get::<_, String>(4),
        ) else {
            skipped += 1;
            issue.get_or_insert_with(|| "会话索引字段格式异常".to_string());
            continue;
        };
        if !safe_session_id(&id) {
            skipped += 1;
            issue.get_or_insert_with(|| "会话 ID 格式异常".to_string());
            continue;
        }
        let empty_draft = title.trim().is_empty() && row.get::<_, bool>(5).map_err(db_error)?;
        let legacy_stub = row.get::<_, bool>(6).map_err(db_error)?;
        let has_history = match locator.find(&workspace, &id) {
            Ok(Some(_)) => true,
            Ok(None) if empty_draft || legacy_stub => continue,
            Ok(None) => false,
            Err(reason) => {
                issue.get_or_insert(reason);
                false
            }
        };
        if !has_history {
            skipped += 1;
        }
        sessions.push(json!({
            "id": id, "workspace": workspace, "updatedAt": updated_at, "type": kind,
            "title": if title.trim().is_empty() { "(无标题)" } else { &title },
            "hasHistory": has_history,
        }));
    }
    let notice = if skipped > 0 {
        let reason = issue
            .as_deref()
            .unwrap_or("未在 projects 下找到可用的本地正文");
        Some(format!("有 {skipped} 条 5.x 原生会话无法复制。{reason}。"))
    } else if sessions.is_empty() {
        Some("当前 IDE 账号下未找到有本地正文的 5.x 原生会话，请核对 WorkBuddy Code 登录账号和数据目录。".into())
    } else {
        None
    };
    Ok(
        json!({ "sourceUid": uid, "sessions": sessions, "dataRoot": home.to_string_lossy(), "notice":notice }),
    )
}

/// 克隆选中的 5.x 对话给目标账号。应在 IDE 关闭后调用。
pub fn copy_sessions(source_uid: &str, target_uid: &str, items: &[NativeCopyItem]) -> Result<Value, String> {
    if items.is_empty() { return Ok(json!({"copied": [], "errors": []})); }
    if !crate::modules::vscode_session::is_safe_uid(source_uid)
        || !crate::modules::vscode_session::is_safe_uid(target_uid)
    {
        return Err("CodeBuddy 账号 uid 非法，拒绝迁移原生对话".into());
    }
    if source_uid == target_uid { return Err("源账号与目标账号相同，无需复制对话".into()); }
    if codebuddy_cli::has_live_session(chrono::Utc::now().timestamp_millis()) {
        return Err("检测到正在运行的 CodeBuddy Code 会话。请先结束活跃对话，再迁移 5.x 对话记录。".into());
    }
    let home = codebuddy_home().ok_or("无法定位 CodeBuddy 配置目录")?;
    let database = home.join(DB_NAME);
    if !database.is_file() { return Err("未找到 CodeBuddy 5.x 对话数据库".into()); }
    let paths = link_paths();
    let store = match session_link::load_store(&paths) {
        StoreState::Missing => None,
        StoreState::Ready(store) => Some(store),
        StoreState::Unavailable(error) => return Err(format!("5.x 关联索引不可用，无法防止重复复制：{error}")),
    };
    let mut already_linked = Vec::new();
    let mut copy_items = Vec::new();
    if let Some(store) = &store {
        for item in items {
            let existing = store.groups.iter().find_map(|group| {
                let source = session_link::active_member_for(group, source_uid)?;
                if source.session_id != item.conversation_id { return None; }
                let target = session_link::active_member_for(group, target_uid)?;
                Some((group.id.clone(), target.session_id.clone()))
            });
            if let Some((group_id, target_session_id)) = existing {
                let title = conversation_meta(&home, source_uid, &item.conversation_id)
                    .map(|meta| meta.display_title().to_string()).unwrap_or_default();
                already_linked.push(json!({"conversationId":item.conversation_id,"targetConversationId":target_session_id,"groupId":group_id,"title":title}));
            } else {
                copy_items.push(item.clone());
            }
        }
    } else {
        copy_items.extend_from_slice(items);
    }
    if copy_items.is_empty() {
        return Ok(json!({"sourceUid":source_uid,"targetUid":target_uid,"copied":[],"alreadyLinked":already_linked,"errors":[]}));
    }
    let backup = backup_dir().join("codebuddy-native-conversations")
        .join(format!("{}-{}", utc_iso(), uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&backup).map_err(|e| format!("创建 CodeBuddy 数据库备份目录失败：{e}"))?;
    let backup_db = backup.join(DB_NAME);
    snapshot_database(&database, &backup_db)?;
    verify_snapshot(&backup_db)?;
    let mut conn = Connection::open(&database).map_err(|e| format!("打开 CodeBuddy 对话数据库失败：{e}"))?;
    let columns = table_columns(&conn)?;
    for required in ["id", "user_id", "workspace", "title", "created_at", "last_message_at"] {
        if !columns.iter().any(|c| c == required) {
            return Err(format!("CodeBuddy 对话数据库结构不兼容（缺少 {required}），没有迁移任何对话"));
        }
    }
    let mut tx = conn.transaction().map_err(|e| format!("开始对话迁移事务失败：{e}"))?;
    let mut copied = Vec::new();
    let mut errors = Vec::new();
    let mut locator = HistoryLocator::new(&home);
    for item in &copy_items {
        let mut savepoint = tx.savepoint().map_err(|e| format!("创建单条对话迁移事务失败：{e}"))?;
        match copy_one(&savepoint, &mut locator, source_uid, target_uid, item, &columns) {
            Ok(entry) => match savepoint.commit() {
                Ok(()) => copied.push(entry),
                Err(error) => errors.push(json!({"conversationId": item.conversation_id, "error": format!("提交单条对话迁移失败：{error}")})),
            },
            Err(error) => {
                let _ = savepoint.rollback();
                errors.push(json!({"conversationId": item.conversation_id, "error": error}));
            }
        }
    }
    tx.commit().map_err(|e| format!("提交对话迁移失败：{e}"))?;
    Ok(json!({ "sourceUid": source_uid, "targetUid": target_uid, "copied": copied, "alreadyLinked":already_linked,"errors": errors, "backup": backup }))
}

fn table_columns(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn.prepare("PRAGMA table_info(conversations)").map_err(|e| format!("读取对话数据库结构失败：{e}"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1)).map_err(|e| format!("读取对话数据库结构失败：{e}"))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("读取对话数据库结构失败：{e}"))
}

fn copy_one(tx: &Connection, locator: &mut HistoryLocator, source_uid: &str, target_uid: &str,
            item: &NativeCopyItem, columns: &[String]) -> Result<Value, String> {
    let id = item.conversation_id.trim();
    if !safe_session_id(id) { return Err("会话 ID 格式非法".into()); }
    let names = columns.iter().map(|c| format!("\"{}\"", c.replace('"', "\"\""))).collect::<Vec<_>>().join(",");
    let sql = format!("SELECT {names} FROM conversations WHERE id = ?1 AND user_id = ?2 AND deleted_at IS NULL");
    let mut stmt = tx.prepare(&sql).map_err(|e| format!("读取源对话失败：{e}"))?;
    let row = stmt.query_row([id, source_uid], |row| {
        (0..columns.len()).map(|i| row.get::<_, SqlValue>(i)).collect::<rusqlite::Result<Vec<_>>>()
    }).map_err(|_| "找不到该账号下的 CodeBuddy 5.x 对话".to_string())?;
    drop(stmt);
    let get_text = |name: &str| -> Result<String, String> {
        let index = columns.iter().position(|c| c == name).ok_or_else(|| format!("缺少数据库字段 {name}"))?;
        match &row[index] { SqlValue::Text(v) => Ok(v.clone()), _ => Err(format!("对话字段 {name} 类型无效")) }
    };
    let workspace = get_text("workspace")?;
    let title = get_text("title")?;
    let old_project = locator.require(&workspace, id)?;
    let old_jsonl = old_project.join(format!("{id}.jsonl"));
    let jsonl_metadata = fs::symlink_metadata(&old_jsonl).map_err(|_| "源对话 JSONL 文件不存在".to_string())?;
    if !jsonl_metadata.file_type().is_file() { return Err("源对话 JSONL 不是普通文件，拒绝迁移".into()); }
    let new_id = uuid::Uuid::new_v4().simple().to_string();
    let new_jsonl = old_project.join(format!("{new_id}.jsonl"));
    if new_jsonl.exists() || old_project.join(&new_id).exists() { return Err("新会话 ID 冲突，请重试".into()); }
    let sidecar_src = old_project.join(id);
    let sidecar_staging = old_project.join(format!(".tmp-{new_id}"));
    let temp_jsonl = old_project.join(format!(".{new_id}.jsonl.tmp"));
    let sidecar_dst = old_project.join(&new_id);
    if sidecar_staging.exists() || temp_jsonl.exists() {
        return Err("新会话临时路径冲突，请重试".into());
    }
    let mut transaction_row = row;
    set_text(&mut transaction_row, columns, "id", new_id.clone());
    set_text(&mut transaction_row, columns, "user_id", target_uid.to_string());
    set_nullable_text(&mut transaction_row, columns, "runtime_provider", None);
    set_nullable_text(&mut transaction_row, columns, "runtime_session_id", None);
    set_nullable_text(&mut transaction_row, columns, "fork_source_id", None);
    set_nullable_text(&mut transaction_row, columns, "fork_source_request_id", None);
    set_nullable_text(&mut transaction_row, columns, "updated_by", Some("ide".into()));
    set_nullable_text(&mut transaction_row, columns, "status", Some("Pending".into()));
    let next_revision: i64 = tx
        .query_row("SELECT COALESCE(MAX(revision), 0) + 1 FROM conversations", [], |row| row.get(0))
        .map_err(|e| format!("读取对话数据库版本号失败：{e}"))?;
    set_nullable_integer(&mut transaction_row, columns, "revision", Some(next_revision));
    set_nullable_integer(&mut transaction_row, columns, "deleted_at", None);
    set_nullable_integer(&mut transaction_row, columns, "archived_at", None);
    set_nullable_integer(&mut transaction_row, columns, "pinned", Some(0));
    set_nullable_integer(&mut transaction_row, columns, "pinned_at", None);
    set_nullable_integer(&mut transaction_row, columns, "discovery_empty", Some(0));

    let result = (|| {
        relocate_jsonl(&old_jsonl, &temp_jsonl, id, &new_id, &sidecar_src, &sidecar_dst)?;
        if sidecar_src.exists() {
            copy_tree(&sidecar_src, &sidecar_staging, id, &new_id, &sidecar_src, &sidecar_dst)?;
        }
        fs::rename(&temp_jsonl, &new_jsonl).map_err(|e| format!("写入新对话记录失败：{e}"))?;
        if sidecar_staging.exists() {
            fs::rename(&sidecar_staging, &sidecar_dst).map_err(|e| format!("写入组员记录失败：{e}"))?;
        }
        let placeholders = (1..=columns.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(",");
        let insert = format!("INSERT INTO conversations ({names}) VALUES ({placeholders})");
        let params = rusqlite::params_from_iter(transaction_row.iter());
        tx.execute(&insert, params).map_err(|e| format!("登记目标账号对话失败：{e}"))?;
        if table_exists(tx, "conversation_usage")? {
            tx.execute("INSERT OR IGNORE INTO conversation_usage(conversation_id, search_score, list_score, updated_at) VALUES (?1, 0, 0, ?2)",
                rusqlite::params![new_id, chrono::Utc::now().timestamp_millis()])
                .map_err(|e| format!("登记对话索引失败：{e}"))?;
        }
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temp_jsonl);
        let _ = fs::remove_file(&new_jsonl);
        let _ = fs::remove_dir_all(&sidecar_staging);
        let _ = fs::remove_dir_all(&sidecar_dst);
        return Err(error);
    }
    Ok(json!({ "conversationId": id, "newConversationId": new_id, "title": title, "workspace": workspace }))
}

fn set_text(row: &mut [SqlValue], columns: &[String], name: &str, value: String) {
    if let Some(i) = columns.iter().position(|c| c == name) { row[i] = SqlValue::Text(value); }
}
fn set_nullable_text(row: &mut [SqlValue], columns: &[String], name: &str, value: Option<String>) {
    if let Some(i) = columns.iter().position(|c| c == name) { row[i] = value.map(SqlValue::Text).unwrap_or(SqlValue::Null); }
}
fn set_nullable_integer(row: &mut [SqlValue], columns: &[String], name: &str, value: Option<i64>) {
    if let Some(i) = columns.iter().position(|c| c == name) { row[i] = value.map(SqlValue::Integer).unwrap_or(SqlValue::Null); }
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, String> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)", [table], |row| row.get(0))
        .map_err(|e| format!("检查对话数据库表失败：{e}"))
}

fn relocate_jsonl(
    src: &Path,
    dst: &Path,
    old_id: &str,
    new_id: &str,
    old_sidecar_dir: &Path,
    new_sidecar_dir: &Path,
) -> Result<(), String> {
    let input = File::open(src).map_err(|e| format!("读取对话记录失败：{e}"))?;
    let mut reader = BufReader::new(input);
    let output = OpenOptions::new().write(true).create_new(true).open(dst)
        .map_err(|e| format!("创建临时对话记录失败：{e}"))?;
    let mut writer = BufWriter::new(output);
    let mut line = String::new();
    loop {
        line.clear();
        let bytes = reader.read_line(&mut line).map_err(|e| format!("读取对话记录失败：{e}"))?;
        if bytes == 0 { break; }
        if line.trim().is_empty() {
            writer.write_all(b"\n").map_err(|e| format!("写入临时对话记录失败：{e}"))?;
            continue;
        }
        let mut value: Value = serde_json::from_str(line.trim_end()).map_err(|e| format!("对话记录格式异常，未迁移：{e}"))?;
        relocate_json_value(&mut value, old_id, new_id, old_sidecar_dir, new_sidecar_dir);
        serde_json::to_writer(&mut writer, &value).map_err(|e| format!("重写对话记录失败：{e}"))?;
        writer.write_all(b"\n").map_err(|e| format!("写入临时对话记录失败：{e}"))?;
    }
    writer.flush().map_err(|e| format!("刷新临时对话记录失败：{e}"))
}

fn relocate_json_value(value: &mut Value, old_id: &str, new_id: &str, old_sidecar_dir: &Path, new_sidecar_dir: &Path) {
    match value {
        Value::String(s) => {
            *s = relocate_string(s, old_id, new_id, old_sidecar_dir, new_sidecar_dir);
        }
        Value::Array(items) => items.iter_mut().for_each(|v| relocate_json_value(v, old_id, new_id, old_sidecar_dir, new_sidecar_dir)),
        Value::Object(map) => map.values_mut().for_each(|v| relocate_json_value(v, old_id, new_id, old_sidecar_dir, new_sidecar_dir)),
        _ => {}
    }
}

fn relocate_string(value: &str, old_id: &str, new_id: &str, old_sidecar_dir: &Path, new_sidecar_dir: &Path) -> String {
    let mut relocated = value.to_string();
    let is_persisted_output = relocated.starts_with("<persisted-output>\n")
        || (relocated.starts_with("Error: result ") && relocated.contains("Output has been saved to "));
    if is_persisted_output {
        let old_path = old_sidecar_dir.to_string_lossy();
        let new_path = new_sidecar_dir.to_string_lossy();
        let old = ide_path(&old_path);
        let new = ide_path(&new_path);
        relocated = relocated.replace(old_path.as_ref(), new.as_ref());
        if old != old_path {
            relocated = relocated.replace(old.as_ref(), new.as_ref());
        }
    }
    if relocated == old_id { new_id.to_string() } else { relocated }
}

fn copy_tree(src: &Path, dst: &Path, old_id: &str, new_id: &str, old_sidecar_dir: &Path, new_sidecar_dir: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(src).map_err(|e| format!("读取组员记录目录失败：{e}"))?;
    if metadata.file_type().is_symlink() { return Err("组员记录含有符号链接，拒绝复制".into()); }
    fs::create_dir_all(dst).map_err(|e| format!("创建组员记录目录失败：{e}"))?;
    for item in fs::read_dir(src).map_err(|e| format!("读取组员记录目录失败：{e}"))? {
        let item = item.map_err(|e| format!("读取组员记录失败：{e}"))?;
        let ty = item.file_type().map_err(|e| format!("读取组员记录类型失败：{e}"))?;
        let target = dst.join(item.file_name());
        if ty.is_dir() { copy_tree(&item.path(), &target, old_id, new_id, old_sidecar_dir, new_sidecar_dir)?; }
        else if ty.is_file() { copy_sidecar_file(&item.path(), &target, old_id, new_id, old_sidecar_dir, new_sidecar_dir)?; }
        else { return Err("组员记录含有特殊文件，拒绝复制".into()); }
    }
    Ok(())
}

fn copy_sidecar_file(src: &Path, dst: &Path, old_id: &str, new_id: &str, old_sidecar_dir: &Path, new_sidecar_dir: &Path) -> Result<(), String> {
    let extension = src.extension().and_then(|value| value.to_str()).unwrap_or("");
    if extension.eq_ignore_ascii_case("jsonl") {
        return relocate_jsonl(src, dst, old_id, new_id, old_sidecar_dir, new_sidecar_dir);
    }
    if extension.eq_ignore_ascii_case("json")
        && fs::metadata(src).map(|meta| meta.len() <= 0x1000000).unwrap_or(false)
    {
        let bytes = fs::read(src).map_err(|e| format!("读取组员 JSON 记录失败：{e}"))?;
        if let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) {
            relocate_json_value(&mut value, old_id, new_id, old_sidecar_dir, new_sidecar_dir);
            let mut output = Vec::new();
            serde_json::to_writer(&mut output, &value).map_err(|e| format!("重写组员 JSON 记录失败：{e}"))?;
            output.push(b'\n');
            return fs::write(dst, output).map_err(|e| format!("写入组员 JSON 记录失败：{e}"));
        }
    }
    fs::copy(src, dst).map_err(|e| format!("复制组员记录失败：{e}"))?;
    Ok(())
}

fn snapshot_database(source: &Path, destination: &Path) -> Result<(), String> {
    let src = Connection::open(source).map_err(|e| format!("打开对话数据库备份源失败：{e}"))?;
    let mut dst = Connection::open(destination).map_err(|e| format!("创建对话数据库备份失败：{e}"))?;
    let backup = Backup::new(&src, &mut dst).map_err(|e| format!("初始化对话数据库备份失败：{e}"))?;
    let deadline = Instant::now() + DB_BACKUP_TIMEOUT;
    loop {
        match backup.step(DB_BACKUP_PAGES_PER_STEP) {
            Ok(StepResult::Done) => return Ok(()),
            Ok(StepResult::Busy) | Ok(StepResult::Locked) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(StepResult::Busy) | Ok(StepResult::Locked) => return Err("CodeBuddy 对话数据库正被占用，备份超时".into()),
            Ok(_) => {},
            Err(e) => return Err(format!("备份 CodeBuddy 对话数据库失败：{e}")),
        }
    }
}

fn verify_snapshot(path: &Path) -> Result<(), String> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("CodeBuddy 数据库备份无法回读：{e}"))?;
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|e| format!("CodeBuddy 数据库备份完整性检查失败：{e}"))?;
    if result != "ok" {
        return Err(format!("CodeBuddy 数据库备份未通过完整性检查：{result}"));
    }
    let has_conversations: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversations')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("CodeBuddy 数据库备份缺少对话目录：{e}"))?;
    if !has_conversations {
        return Err("CodeBuddy 数据库备份不含 conversations 表".into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// CodeBuddy 5.x linked conversations
// ---------------------------------------------------------------------------

fn link_paths() -> SessionPaths { SessionPaths::for_codebuddy_native() }

/// Unlink one account member without touching the CodeBuddy conversation files.
pub fn remove_linked_member(variant: WbVariant, group_id: &str, member_id: &str) -> Result<Value, String> {
    let raw_id = group_id.strip_prefix("native:").unwrap_or(group_id);
    let paths = link_paths();
    let _lock = session_link::try_acquire_client_ops_lock(&paths)?;
    let (removed_group, remaining) = session_link::with_link_store_write(&paths, |store| {
        let group = store.groups.iter_mut().find(|g| g.id == raw_id && g.variant == variant)
            .ok_or_else(|| "5.x 会话关联组不存在".to_string())?;
        if !group.members.iter().any(|m| m.member_id == member_id) {
            return Err("关联成员不存在，请刷新后重试".to_string());
        }
        group.members.retain(|m| m.member_id != member_id);
        group.pair_bases.retain(|pair| !pair.member_ids.iter().any(|id| id == member_id));
        let remaining = group.members.len();
        if remaining == 0 { store.groups.retain(|g| g.id != raw_id); }
        Ok((remaining == 0, remaining))
    })?;
    Ok(json!({"status":if removed_group{"groupRemoved"}else{"removed"},"client":"codebuddyIde","groupId":format!("native:{raw_id}"),"memberId":member_id,"remaining":remaining}))
}

/// Remove the native link metadata only; the conversations remain in each account.
pub fn delete_linked_group(variant: WbVariant, group_id: &str) -> Result<Value, String> {
    let raw_id = group_id.strip_prefix("native:").unwrap_or(group_id);
    let paths = link_paths();
    let _lock = session_link::try_acquire_client_ops_lock(&paths)?;
    let removed = session_link::with_link_store_write(&paths, |store| {
        let count = store.groups.iter().find(|g| g.id == raw_id && g.variant == variant)
            .map(|g| g.members.len()).ok_or_else(|| "5.x 会话关联组不存在".to_string())?;
        store.groups.retain(|g| g.id != raw_id);
        Ok(count)
    })?;
    Ok(json!({"status":"groupRemoved","client":"codebuddyIde","groupId":format!("native:{raw_id}"),"removed":removed}))
}

/// Summaries and details for the main "关联会话" page. Native groups live in a separate
/// namespace from legacy IDE history, but are presented as CodeBuddy IDE groups in the UI.
pub fn linked_group_summaries(variant: WbVariant) -> Result<Vec<Value>, String> {
    let paths = link_paths();
    let store = match session_link::load_store(&paths) {
        StoreState::Missing => return Ok(Vec::new()),
        StoreState::Unavailable(reason) => return Err(reason),
        StoreState::Ready(store) => store,
    };
    let home = codebuddy_home().ok_or("无法定位 CodeBuddy 数据目录")?;
    let conn = Connection::open_with_flags(home.join(DB_NAME), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("读取 CodeBuddy 对话目录失败：{e}"))?;
    let accounts = account::load_accounts_at(&account::accounts_file_in(&paths.store_root));
    Ok(store.groups.iter().filter(|group| group.variant == variant)
        .map(|group| linked_group_payload(&home, &conn, &paths, group, variant, &accounts, false))
        .collect())
}

pub fn linked_group_detail(variant: WbVariant, group_id: &str) -> Result<Value, String> {
    let raw_id = group_id.strip_prefix("native:").unwrap_or(group_id);
    let paths = link_paths();
    let store = match session_link::load_store(&paths) {
        StoreState::Ready(store) => store,
        StoreState::Missing => return Err("5.x 会话关联组不存在".into()),
        StoreState::Unavailable(reason) => return Err(reason),
    };
    let group = store.groups.iter().find(|group| group.id == raw_id && group.variant == variant)
        .ok_or_else(|| "5.x 会话关联组不存在".to_string())?;
    let home = codebuddy_home().ok_or("无法定位 CodeBuddy 数据目录")?;
    let conn = Connection::open_with_flags(home.join(DB_NAME), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("读取 CodeBuddy 对话目录失败：{e}"))?;
    let accounts = account::load_accounts_at(&account::accounts_file_in(&paths.store_root));
    Ok(linked_group_payload(&home, &conn, &paths, group, variant, &accounts, true))
}

fn linked_group_payload(home: &Path, conn: &Connection, paths: &SessionPaths, group: &LinkGroup, variant: WbVariant, accounts: &[Value], include_detail: bool) -> Value {
    let mut members = Vec::new();
    let mut locator = HistoryLocator::new(home);
    for member in &group.members {
        let meta = conversation_meta_with_conn(conn, &member.uid, &member.session_id).unwrap_or_default();
        let title = meta.display_title().to_string();
        let has_custom_title = meta.custom_title.as_deref().is_some_and(|value| !value.trim().is_empty());
        let content = if include_detail {
            native_content_with_conn(conn, &mut locator, &member.uid, &member.session_id)
        } else {
            ContentState::Unavailable("列表摘要延迟检查会话正文".into())
        };
        let account = accounts.iter().find(|row| account::get_str(row, "uid").as_deref() == Some(member.uid.as_str()));
        let account_name = account.map(account::account_display_name).unwrap_or_else(|| member.uid.clone());
        let account_id = account.and_then(|row| account::get_str(row, "id")).or_else(|| member.account_id.clone());
        members.push((member.clone(), account_name, account_id, title, meta.workspace, meta.last_message_at, content, has_custom_title));
    }
    let active = members.iter().enumerate().filter(|(_, row)| row.0.state == MemberState::Active).map(|(index, _)| index).collect::<Vec<_>>();
    let mut matrix = std::collections::HashMap::new();
    for &source_index in &active {
        for &target_index in &active {
            if source_index == target_index { continue; }
            let source = &members[source_index]; let target = &members[target_index];
            let baseline = session_link::load_pair_baseline(paths, group, &source.0.member_id, &target.0.member_id);
            let decision = session_link::decide_sync(&source.6, &target.6, &baseline);
            matrix.insert((source_index, target_index), decision);
        }
    }
    let mut safe_candidates = active.iter().copied().filter(|&candidate| {
        matches!(members[candidate].6, ContentState::Ready(_)) && active.iter().copied().filter(|&other| other != candidate).all(|other|
            matrix.get(&(candidate, other)).is_some_and(|decision| matches!(decision.verdict, SyncVerdict::Identical | SyncVerdict::FastForward)))
    }).collect::<Vec<_>>();
    safe_candidates.sort_by(|&left, &right| members[left].0.uid.cmp(&members[right].0.uid).then_with(|| members[left].0.member_id.cmp(&members[right].0.member_id)));
    let safe_source = safe_candidates.first().copied();
    let mut has_behind = false; let mut has_diverge = false; let mut has_missing = false;
    let mut detail_members = Vec::new();
    for (index, (member, account_name, account_id, title, workspace, updated_at, content, _has_custom_title)) in members.iter().enumerate() {
        let (version_status, reason) = match member.state {
            MemberState::Stale => ("stale", "该副本已标记为失效".to_string()),
            MemberState::Superseded => ("superseded", "该副本已被更新成员替代".to_string()),
            MemberState::Active => match content {
                ContentState::Missing => { has_missing = true; ("missing", "会话内容不存在，无法同步".to_string()) },
                ContentState::Unavailable(reason) => ("unknown", reason.clone()),
                ContentState::Ready(_) => if let Some(source) = safe_source {
                    if index == source || matrix.get(&(source,index)).is_some_and(|d| d.verdict == SyncVerdict::Identical) {
                        ("latest", if index == source { String::new() } else { "内容与操作来源一致".into() })
                    } else if matrix.get(&(source,index)).is_some_and(|d| d.verdict == SyncVerdict::FastForward) {
                        has_behind = true; ("behind", "来源副本包含可安全同步的新内容".into())
                    } else { ("unknown", "重新检查后无法确认此成员状态".into()) }
                } else {
                    let divergence = active.iter().filter_map(|other| matrix.get(&(*other,index))).find(|d| d.verdict == SyncVerdict::Diverge);
                    if let Some(decision) = divergence { has_diverge = true; ("diverge", decision.reason.clone()) }
                    else { ("unknown", "缺少可比较的关联成员".into()) }
                },
            },
        };
        if include_detail {
            let count = match content { ContentState::Ready(snapshot) => Some(snapshot.normalized.record_count), _ => None };
            detail_members.push(json!({"memberId":member.member_id,"accountId":account_id,"uid":member.uid,"sessionId":member.session_id,"accountName":account_name,"variant":variant.as_str(),"linkState":member.state.as_str(),"versionStatus":version_status,"title":title,"projectLabel":workspace,"updatedAt":updated_at,"recordCount":count,"contentState":match content{ContentState::Ready(_)=>"ready",ContentState::Missing=>"missing",ContentState::Unavailable(_)=>"unavailable"},"reason":reason,"canBeSource":member.state==MemberState::Active&&matches!(content,ContentState::Ready(_))}));
        }
    }
    let summary_status = if safe_source.is_some() { if has_behind { "behind" } else { "latest" } } else if has_diverge { "diverge" } else if has_missing { "missing" } else { "unknown" };
    let title = members.iter().find(|member| member.7).map(|member| member.3.trim())
        .filter(|title| !title.is_empty())
        .or_else(|| members.iter().map(|member| member.3.trim()).find(|title| !title.is_empty()))
        .unwrap_or("会话组");
    let workspace = members.iter().map(|member| member.4.as_str()).find(|workspace| !workspace.is_empty()).unwrap_or("");
    let project_label = Path::new(workspace).file_name().and_then(|name| name.to_str()).unwrap_or(workspace);
    let latest = members.iter().map(|member| member.5).max().unwrap_or(0);
    let names = members.iter().map(|member| member.1.clone()).collect::<Vec<_>>();
    let group_id = format!("native:{}", group.id);
    let mut result = json!({"key":format!("codebuddyIde:{}:{}",variant.as_str(),group_id),"client":"codebuddyIde","variantScope":variant.as_str(),"groupId":group_id,"groupVariant":variant.as_str(),"title":title,"projectLabel":project_label,"latestActivityAt":latest,"memberCount":group.members.len(),"activeMemberCount":active.len(),"accountNames":names,"summaryStatus":summary_status,"summaryText":match summary_status{"latest"=>"关联副本内容一致","behind"=>"有副本落后，可安全同步","diverge"=>"多个副本有不同更新","missing"=>"有副本内容缺失",_=>if include_detail{"无法确认关联内容"}else{"打开详情时检查会话内容"}},"safeSourceMemberId":safe_source.map(|index|members[index].0.member_id.clone()),"hasSafeSource":safe_source.is_some()});
    if include_detail { result["members"]=json!(detail_members); result["addTargets"]=json!([]); }
    result
}

fn account_meta_for_uid(paths: &SessionPaths, uid: &str) -> (Option<String>, Option<String>) {
    account::load_accounts_at(&account::accounts_file_in(&paths.store_root))
        .iter()
        .find(|row| account::get_str(row, "uid").as_deref() == Some(uid))
        .map(|row| (account::get_str(row, "id"), Some(account::account_display_name(row))))
        .unwrap_or((None, None))
}

fn conversation_meta(home: &Path, uid: &str, id: &str) -> Result<ConversationMeta, String> {
    let conn = Connection::open_with_flags(home.join(DB_NAME), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("读取 CodeBuddy 对话目录失败：{e}"))?;
    conversation_meta_with_conn(&conn, uid, id)
}

fn conversation_meta_with_conn(conn: &Connection, uid: &str, id: &str) -> Result<ConversationMeta, String> {
    let columns = table_columns(conn)?;
    let custom_title_expr = if columns.iter().any(|column| column == "custom_title") {
        "custom_title"
    } else {
        "NULL"
    };
    conn.query_row(
        &format!("SELECT workspace, title, {custom_title_expr}, last_message_at FROM conversations WHERE id=?1 AND user_id=?2 AND deleted_at IS NULL"),
        [id, uid],
        |row| Ok(ConversationMeta {
            workspace: row.get(0)?,
            title: row.get(1)?,
            custom_title: row.get(2)?,
            last_message_at: row.get(3)?,
        }),
    ).map_err(|_| "找不到该账号下的 CodeBuddy 5.x 对话".to_string())
}

fn native_content(home: &Path, locator: &mut HistoryLocator, uid: &str, id: &str) -> ContentState {
    let conn = match Connection::open_with_flags(home.join(DB_NAME), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(conn) => conn,
        Err(error) => return ContentState::Unavailable(format!("读取 CodeBuddy 对话目录失败：{error}")),
    };
    native_content_with_conn(&conn, locator, uid, id)
}

fn native_content_with_conn(conn: &Connection, locator: &mut HistoryLocator, uid: &str, id: &str) -> ContentState {
    let meta = match conversation_meta_with_conn(conn, uid, id) {
        Ok(value) => value,
        Err(reason) => return ContentState::Unavailable(reason),
    };
    let project = match locator.find(&meta.workspace, id) {
        Ok(Some(value)) => value,
        Ok(None) => return ContentState::Missing,
        Err(reason) => return ContentState::Unavailable(reason),
    };
    let path = project.join(format!("{id}.jsonl"));
    let sidecar = project.join(id);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => read_native_snapshot(&path, id, &sidecar),
        Ok(_) => ContentState::Unavailable("CodeBuddy 对话记录不是普通文件".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ContentState::Missing,
        Err(e) => ContentState::Unavailable(format!("CodeBuddy 对话记录无法读取：{e}")),
    }
}

/// Normalize with the same substitutions used by native copy: exact conversation IDs and
/// persisted-output sidecar paths. Canonical JSON avoids false diffs from object key order.
fn read_native_snapshot(path: &Path, own_id: &str, sidecar: &Path) -> ContentState {
    let before = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ContentState::Missing,
        Err(error) => return ContentState::Unavailable(format!("CodeBuddy 对话记录无法读取：{error}")),
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => return ContentState::Unavailable(format!("CodeBuddy 对话记录读取失败：{error}")),
    };
    let after = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return ContentState::Unavailable("CodeBuddy 对话在读取时发生变化，无法确认".into()),
    };
    if before.len() != after.len() || before.modified().ok() != after.modified().ok() {
        return ContentState::Unavailable("CodeBuddy 对话在读取时发生变化，无法确认".into());
    }
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => return ContentState::Unavailable("CodeBuddy 对话记录不是有效 UTF-8".into()),
    };
    if text.trim().is_empty() { return ContentState::Unavailable("CodeBuddy 对话内容为空".into()); }
    let mut lines = text.split('\n').collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty()) { lines.pop(); }
    let placeholder_sidecar = Path::new("<codebuddy-sidecar>");
    let mut digests = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() { return ContentState::Unavailable(format!("CodeBuddy 对话第 {} 行为空", index + 1)); }
        let mut value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => return ContentState::Unavailable(format!("CodeBuddy 对话第 {} 行无法解析", index + 1)),
        };
        relocate_json_value(&mut value, own_id, SESSION_ID_MARKER, sidecar, placeholder_sidecar);
        let canonical = match serde_json::to_string(&value) {
            Ok(value) => value,
            Err(error) => return ContentState::Unavailable(format!("CodeBuddy 对话第 {} 行无法规范化：{error}", index + 1)),
        };
        digests.push(session_link::line_digest_of(&canonical));
    }
    let normalized = NormalizedContent { record_count: digests.len(), total_digest: session_link::total_digest_of(&digests), line_digests: digests };
    ContentState::Ready(ContentSnapshot { full_digest: session_link::full_digest_of(text.as_bytes()), text, normalized })
}

/// 复制成功后把来源与副本登记为一组，并以复制时的内容建立共同基线。
pub fn register_copied_links(variant: WbVariant, report: &Value) -> Vec<Value> {
    let Some(source_uid) = report.get("sourceUid").and_then(Value::as_str) else {
        return vec![json!({"error":"复制报告缺少来源账号，未建立关联"})];
    };
    let Some(target_uid) = report.get("targetUid").and_then(Value::as_str) else {
        return vec![json!({"error":"复制报告缺少目标账号，未建立关联"})];
    };
    let Some(home) = codebuddy_home() else { return vec![json!({"error":"无法定位 CodeBuddy 数据目录"})]; };
    let paths = link_paths();
    let (source_account_id, _) = account_meta_for_uid(&paths, source_uid);
    let (target_account_id, _) = account_meta_for_uid(&paths, target_uid);
    let copied = report.get("copied").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut errors = Vec::new();
    let mut locator = HistoryLocator::new(&home);
    for item in copied {
        let (Some(old_id), Some(new_id)) = (
            item.get("conversationId").and_then(Value::as_str),
            item.get("newConversationId").and_then(Value::as_str),
        ) else { errors.push(json!({"error":"复制结果缺少会话 ID"})); continue; };
        let source = native_content(&home, &mut locator, source_uid, old_id);
        let target = native_content(&home, &mut locator, target_uid, new_id);
        let (ContentState::Ready(source), ContentState::Ready(target)) = (source, target) else {
            errors.push(json!({"conversationId":old_id,"error":"复制已完成，但内容无法验证，未建立关联"})); continue;
        };
        if source.normalized.line_digests != target.normalized.line_digests {
            errors.push(json!({"conversationId":old_id,"error":"复制副本与来源内容不一致，未建立关联"})); continue;
        }
        let meta = match conversation_meta(&home, source_uid, old_id) {
            Ok(value) => value,
            Err(error) => { errors.push(json!({"conversationId":old_id,"error":error})); continue; }
        };
        let workspace = project_id(&meta.workspace);
        let source_uid = source_uid.to_string();
        let target_uid = target_uid.to_string();
        let old_id = old_id.to_string();
        let new_id = new_id.to_string();
        let source_account_id = source_account_id.clone();
        let target_account_id = target_account_id.clone();
        let normalized = source.normalized.clone();
        let paths_for_write = paths.clone();
        let error_id = old_id.clone();
        let result = session_link::with_link_store_write(&paths, move |store| {
            let group_index = store.groups.iter().position(|group| group.variant == variant && group.members.iter().any(|m| m.uid == source_uid && m.session_id == old_id));
            let index = group_index.unwrap_or_else(|| {
                store.groups.push(LinkGroup { id: uuid::Uuid::new_v4().to_string(), variant, created_at: chrono::Utc::now().timestamp_millis(), members: Vec::new(), pair_bases: Vec::new() });
                store.groups.len() - 1
            });
            let group = &mut store.groups[index];
            let member_id = |group: &LinkGroup, uid: &str, session_id: &str| group.members.iter().find(|m| m.uid == uid && m.session_id == session_id).map(|m| m.member_id.clone());
            let source_member_id = member_id(group, &source_uid, &old_id).unwrap_or_else(|| {
                let id = uuid::Uuid::new_v4().to_string();
                session_link::add_active_member(group, LinkMember { member_id:id.clone(), account_id:source_account_id, uid:source_uid.clone(), session_id:old_id.clone(), variant:Some(variant), state:MemberState::Active, linked_at:chrono::Utc::now().timestamp_millis(), last_synced_at:None }); id
            });
            let target_member_id = member_id(group, &target_uid, &new_id).unwrap_or_else(|| {
                let id = uuid::Uuid::new_v4().to_string();
                session_link::add_active_member(group, LinkMember { member_id:id.clone(), account_id:target_account_id, uid:target_uid.clone(), session_id:new_id.clone(), variant:Some(variant), state:MemberState::Active, linked_at:chrono::Utc::now().timestamp_millis(), last_synced_at:None }); id
            });
            let baseline_ref = uuid::Uuid::new_v4().to_string();
            session_link::save_baseline(&paths_for_write, &baseline_ref, &normalized)?;
            session_link::set_pair_base(group, &source_member_id, &target_member_id, &baseline_ref, NORMALIZATION_VERSION);
            Ok(())
        });
        if let Err(error) = result { errors.push(json!({"conversationId":error_id,"workspace":workspace,"error":error})); }
    }
    errors
}

fn preview_member(member: &LinkMember, content: &ContentState) -> Value {
    let ready = match content { ContentState::Ready(snapshot) => Some(snapshot), _ => None };
    json!({"memberId":member.member_id,"uid":member.uid,"accountId":member.account_id,
        "sessionId":member.session_id,"state":member.state.as_str(),"rawDigest":ready.map(|s|s.full_digest.clone()).unwrap_or_default(),
        "normalizedDigest":ready.map(|s|s.normalized.total_digest.clone()).unwrap_or_default(),
        "recordCount":ready.map(|s|s.normalized.record_count).unwrap_or(0)})
}

fn preview_binding(group: &LinkGroup, source: &LinkMember, target: &LinkMember, source_content: &ContentState, target_content: &ContentState, baseline: &BaselineState, verdict: SyncVerdict, source_meta: &ConversationMeta, target_meta: &ConversationMeta) -> PreviewBinding {
    let member_binding = |member: &LinkMember, content: &ContentState, meta: &ConversationMeta| {
        let snapshot = match content { ContentState::Ready(value) => Some(value), _ => None };
        PreviewMemberBinding { member_id:member.member_id.clone(), account_id:member.account_id.clone(), uid:member.uid.clone(), session_id:member.session_id.clone(), conversation_title:meta.display_title().to_string(), custom_title:meta.custom_title.clone(), raw_digest:snapshot.map(|s|s.full_digest.clone()).unwrap_or_default(), normalized_digest:snapshot.map(|s|s.normalized.total_digest.clone()).unwrap_or_default(), record_count:snapshot.map(|s|s.normalized.record_count).unwrap_or(0) }
    };
    PreviewBinding { variant:group.variant, group_id:group.id.clone(), group_fingerprint:session_link::group_fingerprint(group), source:member_binding(source,source_content,source_meta), target:member_binding(target,target_content,target_meta), baseline_ref:session_link::find_pair_base(group,&source.member_id,&target.member_id).map(|pair|pair.baseline_ref.clone()), baseline_total_digest:baseline.ready().map(|record|record.total_digest.clone()), baseline_record_count:baseline.ready().map(|record|record.record_count), verdict, source_status:None,target_status:None,archive_action:None }
}

fn native_sync_decision(source: &ContentState, target: &ContentState, baseline: &BaselineState, source_meta: &ConversationMeta, target_meta: &ConversationMeta) -> SyncDecision {
    let mut decision = session_link::decide_sync(source, target, baseline);
    let title_metadata_differs = source_meta.display_title().trim() != target_meta.display_title().trim()
        || source_meta.custom_title != target_meta.custom_title;
    if decision.verdict == SyncVerdict::Identical && title_metadata_differs {
        decision.verdict = SyncVerdict::FastForward;
        decision.default_checked = true;
        decision.reason = "对话正文一致，但标题已在来源账号修改；可同步最新标题".into();
    }
    decision
}

/// 生成 5.x 原生对话的关联同步预览。
pub fn links_preview(source_uid: &str, target_acc: &Value, variant: WbVariant) -> Result<Value,String> {
    let target_uid = account::get_str(target_acc,"uid").ok_or("目标账号缺少 uid")?;
    if source_uid == target_uid { return Err("当前账号与目标账号相同，无需同步会话".into()); }
    let home = codebuddy_home().ok_or("无法定位 CodeBuddy 数据目录")?;
    let paths = link_paths();
    let store = match session_link::load_store(&paths) { StoreState::Ready(s)=>s, StoreState::Missing=>return Ok(json!({"supported":true,"storeStatus":"missing","sourceUid":source_uid,"targetUid":target_uid,"groups":[]})), StoreState::Unavailable(e)=>return Ok(json!({"supported":true,"storeStatus":"unavailable","storeError":e,"sourceUid":source_uid,"targetUid":target_uid,"groups":[]})) };
    let mut groups = Vec::new();
    let mut warnings = Vec::new();
    let mut locator = HistoryLocator::new(&home);
    for group in store.groups.iter().filter(|g|g.variant==variant) {
        let (Some(source),Some(target))=(session_link::active_member_for(group,source_uid),session_link::active_member_for(group,&target_uid)) else {continue;};
        let source_meta=conversation_meta(&home,source_uid,&source.session_id)?;
        let target_meta=conversation_meta(&home,&target_uid,&target.session_id)?;
        let source_title=source_meta.display_title().to_string();
        let mut newest_member = source;
        let mut newest_meta = source_meta.clone();
        for member in group.members.iter().filter(|member| member.state == MemberState::Active) {
            let meta = if member.member_id == source.member_id {
                source_meta.clone()
            } else if member.member_id == target.member_id {
                target_meta.clone()
            } else if let Ok(meta) = conversation_meta(&home, &member.uid, &member.session_id) {
                meta
            } else {
                continue;
            };
            if meta.last_message_at > newest_meta.last_message_at {
                newest_member = member;
                newest_meta = meta;
            }
        }
        let source_is_newest = newest_member.member_id == source.member_id;
        if !source_is_newest {
            let source_name = account_meta_for_uid(&paths, source_uid).1.unwrap_or_else(|| "当前账号".into());
            let newest_name = account_meta_for_uid(&paths, &newest_member.uid).1.unwrap_or_else(|| "其他关联账号".into());
            warnings.push(format!(
                "「{source_title}」的最近消息时间显示，当前来源「{source_name}」不是组内最新副本；「{newest_name}」更新更晚。切换只会以当前账号为来源，不会自动取用其他账号的内容。若要带上组内最新进度，请先在关联会话详情中从「{newest_name}」同步。"
            ));
        }
        let source_content=native_content(&home,&mut locator,source_uid,&source.session_id);
        let target_content=native_content(&home,&mut locator,&target_uid,&target.session_id);
        let baseline=session_link::load_pair_baseline(&paths,group,&source.member_id,&target.member_id);
        let decision=native_sync_decision(&source_content,&target_content,&baseline,&source_meta,&target_meta);
        let modes=decision.verdict.available_modes().into_iter().filter(|mode|*mode==SyncMode::FastForward).map(|m|m.as_str()).collect::<Vec<_>>();
        let mut item=json!({"groupId":group.id,"title":source_title,"cwd":source_meta.workspace,"verdict":decision.verdict.as_str(),"extraA":decision.extra_a,"extraB":decision.extra_b,"common":decision.common,"defaultChecked":decision.default_checked && source_is_newest,"availableModes":modes,"reason":decision.reason,"recordCount":{"source":match &source_content{ContentState::Ready(s)=>s.normalized.record_count,_=>0},"target":match &target_content{ContentState::Ready(s)=>s.normalized.record_count,_=>0},"baseline":baseline.ready().map(|b|b.record_count)},"source":preview_member(source,&source_content),"target":preview_member(target,&target_content)});
        if decision.verdict==SyncVerdict::FastForward {
            let binding=preview_binding(group,source,target,&source_content,&target_content,&baseline,decision.verdict,&source_meta,&target_meta);
            match session_link::save_preview_token(&paths,binding) { Ok(token)=>item["previewToken"]=json!(token), Err(e)=>{item["availableModes"]=json!([]);item["defaultChecked"]=json!(false);item["reason"]=json!(format!("同步凭据不可用：{e}"));} }
        }
        groups.push(item);
    }
    let mut groups=groups;
    for group in &mut groups { if let Some(id)=group.get("groupId").and_then(Value::as_str).map(str::to_string) { group["groupId"]=json!(format!("native:{id}")); } }
    Ok(json!({"supported":true,"storeStatus":"ready","sourceUid":source_uid,"targetUid":target_uid,"groups":groups,"warnings":warnings}))
}

/// 校验旧预览凭据后，只允许把来源内容快进到目标；存在分歧时拒绝写入。
pub fn sync_selected(source_uid: &str, target_acc: &Value, selections: &[SyncSelection]) -> Result<Value,String> {
    if selections.is_empty(){return Ok(json!({"synced":[],"skipped":[],"errors":[]}));}
    let target_uid=account::get_str(target_acc,"uid").ok_or("目标账号缺少 uid")?;
    if source_uid==target_uid{return Err("当前账号与目标账号相同，无需同步会话".into());}
    if codebuddy_cli::has_live_session(chrono::Utc::now().timestamp_millis()){return Err("检测到正在运行的 CodeBuddy Code 会话，请先结束后再同步 5.x 对话".into());}
    let _operation_lock=session_link::try_acquire_client_ops_lock(&link_paths())?;
    let home=codebuddy_home().ok_or("无法定位 CodeBuddy 数据目录")?;
    let paths=link_paths();
    let store=match session_link::load_store(&paths){StoreState::Ready(s)=>s,StoreState::Missing=>return Err("5.x 对话关联记录不存在".into()),StoreState::Unavailable(e)=>return Err(e)};
    let mut synced:Vec<Value>=Vec::new();let skipped:Vec<Value>=Vec::new();let mut errors:Vec<Value>=Vec::new();
    let mut locator = HistoryLocator::new(&home);
    for selection in selections {
        let result=(||->Result<Value,String>{
            if selection.mode!=SyncMode::FastForward{return Err("5.x 原生关联目前只允许安全快进；冲突时不会覆盖".into());}
            let token=session_link::load_preview_token(&paths,&selection.preview_token).ok_or("检查结果已过期，请重新检查")?;
            let raw_group_id=selection.group_id.strip_prefix("native:").unwrap_or(&selection.group_id);
            let group=store.groups.iter().find(|g|g.id==raw_group_id).ok_or("会话关联已不存在")?;
            let source=session_link::active_member_for(group,source_uid).ok_or("来源账号没有有效关联成员")?;
            let target=session_link::active_member_for(group,&target_uid).ok_or("目标账号没有有效关联成员")?;
            let source_meta=conversation_meta(&home,source_uid,&source.session_id)?;
            let target_meta=conversation_meta(&home,&target_uid,&target.session_id)?;
            let source_content=native_content(&home,&mut locator,source_uid,&source.session_id);
            let target_content=native_content(&home,&mut locator,&target_uid,&target.session_id);
            let baseline=session_link::load_pair_baseline(&paths,group,&source.member_id,&target.member_id);
            let decision=native_sync_decision(&source_content,&target_content,&baseline,&source_meta,&target_meta);
            let live=preview_binding(group,source,target,&source_content,&target_content,&baseline,decision.verdict,&source_meta,&target_meta);
            let mismatches=session_link::verify_preview(&token,&live);
            if !mismatches.is_empty(){return Err(format!("检查结果已失效：{}",mismatches.join("；")));}
            if !decision.verdict.allows(selection.mode){return Err(format!("当前状态为 {}，不能安全快进",decision.verdict.as_str()));}
            let ContentState::Ready(source_snapshot)=source_content else{return Err("来源内容无法确认".into());};
            let ContentState::Ready(target_snapshot)=target_content else{return Err("目标内容无法确认".into());};
            let recovered_temporary_files=sync_one(&home,&paths,group,source,target,&source_snapshot,&target_snapshot,&source_meta,&target_meta)?;
            Ok(json!({"groupId":selection.group_id,"status":"synced","verdict":decision.verdict.as_str(),"mode":selection.mode.as_str(),"sourceSessionId":source.session_id,"targetSessionId":target.session_id,"recordCount":{"source":source_snapshot.normalized.record_count,"targetBefore":target_snapshot.normalized.record_count,"target":source_snapshot.normalized.record_count},"recoveredTemporaryFiles":recovered_temporary_files}))
        })();
        match result{Ok(item)=>synced.push(item),Err(error)=>errors.push(json!({"groupId":selection.group_id,"error":error}))}
    }
    Ok(json!({"synced":synced,"skipped":skipped,"errors":errors}))
}

fn sync_one(home:&Path,paths:&SessionPaths,group:&LinkGroup,source:&LinkMember,target:&LinkMember,source_snapshot:&ContentSnapshot,target_snapshot:&ContentSnapshot,expected_source_meta:&ConversationMeta,expected_target_meta:&ConversationMeta)->Result<bool,String>{
    let source_meta=conversation_meta(home,&source.uid,&source.session_id)?;
    let target_meta=conversation_meta(home,&target.uid,&target.session_id)?;
    if &source_meta!=expected_source_meta || &target_meta!=expected_target_meta{return Err("会话标题或目录在同步期间发生变化，请重新检查".into());}
    if source_meta.workspace!=target_meta.workspace{return Err("关联副本所属工程不同，拒绝同步".into());}
    let mut locator = HistoryLocator::new(home);
    let project = locator.require(&source_meta.workspace, &source.session_id)?;
    if locator.require(&target_meta.workspace, &target.session_id)? != project {
        return Err("两个关联副本位于不同的原生会话目录，拒绝同步".into());
    }
    let source_file=project.join(format!("{}.jsonl",source.session_id));
    let target_file=project.join(format!("{}.jsonl",target.session_id));
    let source_sidecar=project.join(&source.session_id);let target_sidecar=project.join(&target.session_id);
    if snapshot_digest(read_native_snapshot(&source_file,&source.session_id,&source_sidecar))!=Some(source_snapshot.full_digest.clone()){return Err("来源对话在同步期间发生变化，请重新检查".into());}
    if snapshot_digest(read_native_snapshot(&target_file,&target.session_id,&target_sidecar))!=Some(target_snapshot.full_digest.clone()){return Err("目标对话在同步期间发生变化，请重新检查".into());}
    let backup=backup_dir().join("codebuddy-native-sync").join(format!("{}-{}",utc_iso(),uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&backup).map_err(|e|format!("创建同步备份目录失败：{e}"))?;
    snapshot_database(&home.join(DB_NAME),&backup.join(DB_NAME))?;verify_snapshot(&backup.join(DB_NAME))?;
    fs::copy(&target_file,backup.join(format!("{}.jsonl",target.session_id))).map_err(|e|format!("备份目标对话失败：{e}"))?;
    if target_sidecar.exists(){copy_tree_plain(&target_sidecar,&backup.join(&target.session_id))?;}
    let new_jsonl=project.join(format!(".{}.sync.tmp",target.session_id));
    let old_jsonl=project.join(format!(".{}.sync-old.jsonl",target.session_id));
    let stage_dir=project.join(format!(".{}.sync-stage",target.session_id));
    let old_dir=project.join(format!(".{}.sync-old",target.session_id));
    let mut recovered_temporary_files=false;
    let stale_paths=[&new_jsonl,&old_jsonl,&stage_dir,&old_dir];
    if stale_paths.iter().any(|path|path.exists()) {
        // The current target and its database snapshot are already backed up above. Preserve
        // interrupted transaction artifacts in that backup, then allow the verified fast-forward
        // to proceed. Never discard potentially useful conversation or sidecar data.
        let recovered=backup.join("recovered-sync-residue");
        fs::create_dir_all(&recovered).map_err(|e|format!("创建同步残留恢复目录失败：{e}"))?;
        for (index,path) in stale_paths.iter().enumerate() {
            if !path.exists(){continue;}
            let metadata=fs::symlink_metadata(path).map_err(|e|format!("检查同步残留失败：{e}"))?;
            if metadata.file_type().is_symlink() || (!metadata.file_type().is_file() && !metadata.file_type().is_dir()) {
                return Err("同步残留包含符号链接或特殊文件，已保留现场；请检查同步备份后再重试".into());
            }
            let name=path.file_name().and_then(|name|name.to_str()).unwrap_or("sync-residue");
            let destination=recovered.join(format!("{index}-{name}"));
            fs::rename(path,&destination).map_err(|e|format!("已创建同步备份，但无法安全归档旧临时文件 {}：{e}",destination.display()))?;
            recovered_temporary_files=true;
        }
    }
    relocate_jsonl(&source_file,&new_jsonl,&source.session_id,&target.session_id,&source_sidecar,&target_sidecar)?;
    if source_sidecar.exists(){
        if target_sidecar.exists(){copy_tree(&target_sidecar,&stage_dir,&target.session_id,&target.session_id,&target_sidecar,&target_sidecar)?;}else{fs::create_dir_all(&stage_dir).map_err(|e|e.to_string())?;}
        overlay_tree(&source_sidecar,&stage_dir,&source.session_id,&target.session_id,&source_sidecar,&target_sidecar)?;
    }
    if let Err(e)=fs::rename(&target_file,&old_jsonl){let _=fs::remove_file(&new_jsonl);let _=fs::remove_dir_all(&stage_dir);return Err(format!("暂存目标对话记录失败：{e}"));}
    if let Err(e)=fs::rename(&new_jsonl,&target_file){let _=fs::rename(&old_jsonl,&target_file);let _=fs::remove_file(&new_jsonl);let _=fs::remove_dir_all(&stage_dir);return Err(format!("提交同步后的对话记录失败：{e}"));}
    let mut moved_old=false;
    if source_sidecar.exists(){
        if target_sidecar.exists(){fs::rename(&target_sidecar,&old_dir).map_err(|e|format!("暂存旧组员记录失败：{e}"))?;moved_old=true;}
        if let Err(e)=fs::rename(&stage_dir,&target_sidecar){let _=fs::remove_file(&target_file);let _=fs::rename(&old_jsonl,&target_file);if moved_old{let _=fs::rename(&old_dir,&target_sidecar);}return Err(format!("提交组员记录失败：{e}"));}
    }
    let conn=Connection::open(home.join(DB_NAME)).map_err(|e|format!("打开 CodeBuddy 对话目录失败：{e}"))?;
    let columns=table_columns(&conn)?;
    let mut updates=Vec::new();let mut params:Vec<SqlValue>=Vec::new();
    if columns.iter().any(|c|c=="title"){params.push(SqlValue::Text(source_meta.title.clone()));updates.push(format!("title=?{}",params.len()));}
    if columns.iter().any(|c|c=="custom_title"){params.push(source_meta.custom_title.clone().map(SqlValue::Text).unwrap_or(SqlValue::Null));updates.push(format!("custom_title=?{}",params.len()));}
    if columns.iter().any(|c|c=="last_message_at"){params.push(SqlValue::Integer(source_meta.last_message_at));updates.push(format!("last_message_at=?{}",params.len()));}
    if !updates.is_empty(){let id_index=params.len()+1;let uid_index=id_index+1;params.push(SqlValue::Text(target.session_id.clone()));params.push(SqlValue::Text(target.uid.clone()));let sql=format!("UPDATE conversations SET {} WHERE id=?{} AND user_id=?{}",updates.join(","),id_index,uid_index);conn.execute(&sql,rusqlite::params_from_iter(params)).map_err(|e|format!("更新目标对话目录失败：{e}"))?;}
    let normalized=source_snapshot.normalized.clone();
    session_link::with_link_store_write(paths,|store|{
        let group=store.groups.iter_mut().find(|g|g.id==group.id).ok_or("关联组在同步期间已被删除")?;
        let pair=session_link::find_pair_base(group,&source.member_id,&target.member_id).ok_or("关联基线在同步期间已变化")?.clone();
        let baseline_ref=uuid::Uuid::new_v4().to_string();session_link::save_baseline(paths,&baseline_ref,&normalized)?;
        session_link::set_pair_base(group,&source.member_id,&target.member_id,&baseline_ref,NORMALIZATION_VERSION);
        if let Some(member)=group.members.iter_mut().find(|m|m.member_id==target.member_id){member.last_synced_at=Some(chrono::Utc::now().timestamp_millis());}
        let _=pair;Ok(())
    })?;
    let _=fs::remove_file(&old_jsonl);
    if old_dir.exists(){let _=fs::remove_dir_all(&old_dir);}
    let _=target_snapshot;
    Ok(recovered_temporary_files)
}

fn overlay_tree(src:&Path,dst:&Path,old_id:&str,new_id:&str,old_sidecar:&Path,new_sidecar:&Path)->Result<(),String>{
    let meta=fs::symlink_metadata(src).map_err(|e|format!("读取来源组员记录失败：{e}"))?;if meta.file_type().is_symlink(){return Err("来源组员记录含符号链接，拒绝同步".into());}
    for item in fs::read_dir(src).map_err(|e|e.to_string())?{let item=item.map_err(|e|e.to_string())?;let ty=item.file_type().map_err(|e|e.to_string())?;let target=dst.join(item.file_name());if ty.is_symlink(){return Err("来源组员记录含符号链接，拒绝同步".into());}if ty.is_dir(){fs::create_dir_all(&target).map_err(|e|e.to_string())?;overlay_tree(&item.path(),&target,old_id,new_id,old_sidecar,new_sidecar)?;}else if ty.is_file(){if target.exists(){let m=fs::symlink_metadata(&target).map_err(|e|e.to_string())?;if !m.file_type().is_file(){return Err("目标组员记录含特殊文件，拒绝同步".into());}fs::remove_file(&target).map_err(|e|e.to_string())?;}copy_sidecar_file(&item.path(),&target,old_id,new_id,old_sidecar,new_sidecar)?;}else{return Err("来源组员记录含特殊文件，拒绝同步".into());}}
    Ok(())
}

fn copy_tree_plain(src:&Path,dst:&Path)->Result<(),String>{
    let metadata=fs::symlink_metadata(src).map_err(|e|e.to_string())?;if metadata.file_type().is_symlink(){return Err("备份目录含符号链接，拒绝复制".into());}
    fs::create_dir_all(dst).map_err(|e|e.to_string())?;
    for item in fs::read_dir(src).map_err(|e|e.to_string())?{let item=item.map_err(|e|e.to_string())?;let ty=item.file_type().map_err(|e|e.to_string())?;let target=dst.join(item.file_name());if ty.is_dir(){copy_tree_plain(&item.path(),&target)?;}else if ty.is_file(){fs::copy(item.path(),target).map_err(|e|e.to_string())?;}else{return Err("备份目录含特殊文件，拒绝复制".into());}}
    Ok(())
}

fn snapshot_digest(state:ContentState)->Option<String>{match state{ContentState::Ready(snapshot)=>Some(snapshot.full_digest),_=>None}}
