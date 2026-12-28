use super::*;

#[test]
fn windows_project_keys_match_the_ide() {
    assert_eq!(project_id(r"\\?\D:\开发\demo--app"), "D-开发-demo-app");
    assert_eq!(project_id(r"\\?\UNC\nas\share\测试"), "nas-share-测试");
    let long = format!(r"C:\{}", "目录".repeat(48));
    assert_eq!(project_id(&format!(r"\\?\{long}")), project_id(&long));
    assert_eq!(project_id("/Users/me/demo-app"), "Users-me-demo-app");
}

#[cfg(windows)]
#[test]
fn windows_existing_workspace_resolves_the_ordinary_drive_directory() {
    let fixture = Fixture::new();
    let workspace = fixture.home.join("项目 空格");
    fs::create_dir(&workspace).unwrap();
    let canonical = fs::canonicalize(&workspace).unwrap();
    let canonical = canonical.to_str().unwrap();
    let ordinary = canonical.strip_prefix(r"\\?\").unwrap_or(canonical);
    let expected = fixture.home.join("projects").join(project_id(ordinary));
    fs::create_dir(&expected).unwrap();
    // No cwd field, so the direct path must work even with the fallback disabled.
    fs::write(expected.join("first.jsonl"), r#"{"sessionId":"first"}"#).unwrap();
    fixture
        .conn
        .execute(
            "UPDATE conversations SET workspace=?1 WHERE id='first'",
            [ordinary],
        )
        .unwrap();
    let result = read_sessions(&fixture.conn, &fixture.home, "one").unwrap();
    assert_eq!(result["sessions"][0]["hasHistory"], true, "{result}");
    assert!(fixture.readable());
}

#[test]
fn windows_persisted_output_uses_the_new_session_directory() {
    let old = Path::new(r"\\?\C:\home\.codebuddy\projects\D-demo\source");
    let new = Path::new(r"\\?\C:\home\.codebuddy\projects\D-demo\target");
    let value = "<persisted-output>\nC:\\home\\.codebuddy\\projects\\D-demo\\source\\out.txt";
    assert_eq!(
        relocate_string(value, "source", "target", old, new),
        value.replace("source", "target")
    );
}

struct Fixture {
    home: PathBuf,
    conn: Connection,
}

impl Fixture {
    fn new() -> Self {
        let home = std::env::temp_dir().join(format!("ntr-native-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(home.join("projects")).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(r"
            CREATE TABLE conversations (
                id TEXT PRIMARY KEY, user_id TEXT, workspace TEXT, title TEXT, custom_title TEXT,
                type TEXT, created_at INTEGER, last_message_at INTEGER, deleted_at INTEGER, revision INTEGER
            );
            INSERT INTO conversations VALUES
                ('first', 'one', 'D:\demo', 'old', 'new', 'craft', 1, 2, NULL, 1),
                ('other', 'two', 'D:\demo', 'other', NULL, 'craft', 1, 2, NULL, 2),
                ('gone', 'one', 'D:\demo', 'deleted', NULL, 'craft', 1, 2, 3, 3);
        ").unwrap();
        Self { home, conn }
    }

    fn write_history(&self, dir: &str, cwd: &str) {
        let project = self.home.join("projects").join(dir);
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("first.jsonl"),
            json!({"cwd":cwd, "sessionId":"first"}).to_string(),
        )
        .unwrap();
    }

    fn readable(&self) -> bool {
        let mut locator = HistoryLocator::new(&self.home);
        matches!(
            native_content_with_conn(&self.conn, &mut locator, "one", "first"),
            ContentState::Ready(_)
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn locate_unique_history_for_a_nested_windows_working_directory() {
    let fixture = Fixture::new();
    fixture.write_history("D-demo-child", "d:/DEMO/child");
    assert!(fixture.readable());
    fixture.write_history("duplicate", "d:/demo/child");
    assert!(!fixture.readable());
}

#[test]
fn reject_unrelated_workspaces_and_agent_files() {
    let fixture = Fixture::new();
    fixture.write_history("D-demo-extra", "D:/demo-extra");
    assert!(!fixture.readable());
    fixture.write_history("D-demo-extra", "D:/demo/../unrelated");
    assert!(!fixture.readable());
    fixture.write_history("D-demo/other/subagents", "D:/demo");
    assert!(!fixture.readable());
}

#[test]
fn native_list_and_copy_keep_the_same_project_and_owner() {
    let fixture = Fixture::new();
    fixture.write_history("D-demo-child", r"D:\demo\child");
    let project = fixture.home.join("projects/D-demo-child");
    let agents = project.join("first/subagents");
    fs::create_dir_all(&agents).unwrap();
    fs::write(agents.join("agent.jsonl"), r#"{"sessionId":"first"}"#).unwrap();
    let before = read_sessions(&fixture.conn, &fixture.home, "one").unwrap();
    assert_eq!(before["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(before["sessions"][0]["title"], "new");
    assert_eq!(before["sessions"][0]["hasHistory"], true);
    assert!(before["notice"].is_null());
    let mut locator = HistoryLocator::new(&fixture.home);
    let columns = table_columns(&fixture.conn).unwrap();
    let item = NativeCopyItem {
        conversation_id: "first".into(),
    };
    assert!(copy_one(&fixture.conn, &mut locator, "two", "one", &item, &columns).is_err());
    let report = copy_one(&fixture.conn, &mut locator, "one", "two", &item, &columns).unwrap();
    let id = report["newConversationId"].as_str().unwrap();
    let agent = fs::read_to_string(project.join(id).join("subagents/agent.jsonl")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&agent).unwrap()["sessionId"],
        id
    );
    let target = read_sessions(&fixture.conn, &fixture.home, "two").unwrap();
    let copy = target["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap();
    assert_eq!(copy["workspace"], r"D:\demo");
    assert_eq!(copy["title"], "new");
    assert_eq!(copy["hasHistory"], true);
    let mut after = HistoryLocator::new(&fixture.home);
    let load = |locator: &mut HistoryLocator, owner, id| {
        let ContentState::Ready(data) = native_content_with_conn(&fixture.conn, locator, owner, id)
        else {
            panic!("expected readable native session")
        };
        data.normalized.line_digests
    };
    assert_eq!(
        load(&mut after, "one", "first"),
        load(&mut after, "two", id)
    );
}

#[test]
fn report_missing_or_incompatible_native_storage() {
    let fixture = Fixture::new();
    assert!(list_sessions_in(&fixture.home, "one")
        .unwrap_err()
        .contains("codebuddy.db"));
    assert!(!fixture.home.join(DB_NAME).exists());
    let missing = read_sessions(&fixture.conn, &fixture.home, "one").unwrap();
    assert_eq!(missing["sessions"][0]["hasHistory"], false);
    assert!(missing["notice"].as_str().unwrap().contains("projects"));
    let empty = read_sessions(&fixture.conn, &fixture.home, "unknown").unwrap();
    assert!(empty["sessions"].as_array().unwrap().is_empty());
    assert!(empty["notice"].as_str().unwrap().contains("账号"));
    fixture
        .conn
        .execute_batch("ALTER TABLE conversations DROP COLUMN user_id")
        .unwrap();
    assert!(read_sessions(&fixture.conn, &fixture.home, "one")
        .unwrap_err()
        .contains("user_id"));
}

#[test]
fn empty_pending_drafts_and_unconverted_legacy_rows_are_not_lost_chats() {
    let fixture = Fixture::new();
    fixture.write_history("D-demo", r"D:\demo");
    fs::write(fixture.home.join("projects/D-demo/draft.jsonl"), "").unwrap();
    fixture.conn.execute_batch(r"
        ALTER TABLE conversations ADD COLUMN status TEXT;
        ALTER TABLE conversations ADD COLUMN runtime_provider TEXT;
        UPDATE conversations SET status='Pending', runtime_provider='cbc' WHERE id='first';
        INSERT INTO conversations VALUES
            ('draft', 'one', 'D:\demo', '', NULL, 'craft', 5, 5, NULL, 4, 'Pending', 'cbc'),
            ('old4', 'one', 'D:\demo', 'old', NULL, 'craft', 3, 3, NULL, 5, 'Pending', 'codebuddy-ide-4');
    ").unwrap();
    let list = read_sessions(&fixture.conn, &fixture.home, "one").unwrap();
    assert!(list["notice"].is_null(), "{list}");
    assert_eq!(list["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(list["sessions"][0]["id"], "first");
    assert_eq!(list["sessions"][0]["hasHistory"], true);
    fs::write(
        fixture.home.join("projects/D-demo/draft.jsonl"),
        r#"{"sessionId":"draft"}"#,
    )
    .unwrap();
    let list = read_sessions(&fixture.conn, &fixture.home, "one").unwrap();
    assert_eq!(list["sessions"][0]["id"], "draft");
    assert_eq!(list["sessions"][0]["hasHistory"], true);
}

#[test]
fn direct_match_stays_available_without_a_cwd_in_the_transcript() {
    let fixture = Fixture::new();
    fixture
        .conn
        .execute(
            "UPDATE conversations SET workspace = ?1 WHERE id = 'first'",
            [r"\\?\D:\demo"],
        )
        .unwrap();
    let project = fixture.home.join("projects/D-demo");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("first.jsonl"), r#"{"sessionId":"first"}"#).unwrap();
    let result = read_sessions(&fixture.conn, &fixture.home, "one").unwrap();
    assert_eq!(result["sessions"][0]["hasHistory"], true);
    assert!(fixture.readable());
}

#[cfg(unix)]
#[test]
fn do_not_follow_project_or_transcript_symlinks() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let outside = fixture.home.join("outside");
    let link = fixture.home.join("projects/D-demo");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("first.jsonl"), r#"{"cwd":"D:/demo"}"#).unwrap();
    symlink(&outside, &link).unwrap();
    assert!(!fixture.readable());
    fs::remove_file(&link).unwrap();
    fs::create_dir(&link).unwrap();
    symlink(outside.join("first.jsonl"), link.join("first.jsonl")).unwrap();
    assert!(!fixture.readable());
}
