//! Locate native transcripts without assuming the workspace and the session cwd are identical.
use super::{project_id, safe_session_id};
use serde::Deserialize;
use std::{
    borrow::Cow,
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Read},
    path::{Path, PathBuf},
};

/// Rust canonicalizes Windows paths to verbatim paths. The IDE uses Node's ordinary
/// path spelling when computing project keys and serializing tool output paths.
/// Keep the original OS paths for actual file I/O, especially for long paths.
pub(super) fn ide_path(path: &str) -> Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\"))
        {
            return Cow::Owned(format!(r"\\{}", &rest[4..]));
        }
        if has_drive(rest) {
            return Cow::Borrowed(rest);
        }
    }
    Cow::Borrowed(path)
}

fn has_drive(path: &str) -> bool {
    matches!(
        path.as_bytes(),
        [b'a'..=b'z' | b'A'..=b'Z', b':', b'\\' | b'/', ..]
    )
}

fn comparison_path(path: &str) -> PathBuf {
    let path = ide_path(path);
    if cfg!(windows) || has_drive(&path) || path.starts_with(r"\\") {
        PathBuf::from(path.replace('\\', "/").to_lowercase())
    } else {
        PathBuf::from(path.as_ref())
    }
}

/// WorkBuddy Code can keep a transcript under a child cwd. Only look at the
/// bounded header of a unique fallback file, never at arbitrary agent folders.
fn matches_workspace(file: &Path, workspace: &str, canonical: &str) -> bool {
    #[derive(Deserialize)]
    struct Header {
        cwd: String,
    }
    let Ok(input) = File::open(file) else {
        return false;
    };
    let lines = BufReader::new(input.take(1024 * 1024)).lines().take(32);
    for line in lines.map_while(Result::ok) {
        let Ok(header) = serde_json::from_str::<Header>(&line) else {
            continue;
        };
        let cwd = comparison_path(&header.cwd);
        if cwd
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        {
            return false;
        }
        return [workspace, canonical].iter().any(|root| {
            let root = comparison_path(root);
            !root.as_os_str().is_empty() && cwd.starts_with(root)
        });
    }
    false
}

fn regular_metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("无法检查 5.x 会话存储，{e}")),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes directory junctions.
        if meta.file_attributes() & 0x400 != 0 {
            return Err("会话路径包含 Windows 重解析点，已跳过".into());
        }
    }
    if meta.is_symlink() {
        return Err("会话路径包含符号链接，已跳过".into());
    }
    Ok(Some(meta))
}

// None means the same ID was found under multiple directories.
type FileIndex = HashMap<String, Option<PathBuf>>;

/// Request-local cache. A normal hit never enumerates other workspaces. The
/// fallback enumerates one level at most once per batch and only indexes names.
pub(super) struct HistoryLocator {
    root: PathBuf,
    canonical: HashMap<String, String>,
    index: Option<Result<FileIndex, String>>,
}

impl HistoryLocator {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            root: home.join("projects"),
            canonical: HashMap::new(),
            index: None,
        }
    }

    pub(super) fn find(&mut self, workspace: &str, id: &str) -> Result<Option<PathBuf>, String> {
        if !safe_session_id(id) || workspace.trim().is_empty() {
            return Err("会话 ID 或工作区路径无效".into());
        }
        let canonical = self
            .canonical
            .entry(workspace.to_owned())
            .or_insert_with(|| {
                fs::canonicalize(workspace)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| workspace.to_owned())
            });
        let filename = format!("{id}.jsonl");
        let key = project_id(canonical);
        let original = project_id(workspace);
        for name in std::iter::once(&key).chain((key != original).then_some(&original)) {
            if name.is_empty() || name == "." || name == ".." {
                return Err("CodeBuddy 工作区路径无效".into());
            }
            let dir = self.root.join(name);
            if regular_metadata(&dir)?.is_some_and(|m| m.is_dir()) {
                if let Some(meta) = regular_metadata(&dir.join(&filename))? {
                    if !meta.is_file() {
                        return Err("5.x 对话正文不是普通文件".into());
                    }
                    return Ok((meta.len() > 0).then_some(dir));
                }
            }
        }

        let index = self.index.get_or_insert_with(|| index_files(&self.root));
        let index = index.as_ref().map_err(Clone::clone)?;
        let Some(candidate) = index.get(id) else {
            return Ok(None);
        };
        let dir = candidate
            .as_ref()
            .ok_or("多个项目下存在同 ID 的会话，无法确定正文")?;
        let file = dir.join(filename);
        if !regular_metadata(dir)?.is_some_and(|m| m.is_dir())
            || !regular_metadata(&file)?.is_some_and(|m| m.is_file() && m.len() > 0)
        {
            return Ok(None);
        }
        if !matches_workspace(&file, workspace, canonical) {
            return Err("无法核对会话正文所属的工作区".into());
        }
        Ok(Some(dir.clone()))
    }

    /// Resolve again for writing. Never allow a copy or sync outside projects/.
    pub(super) fn require(&mut self, workspace: &str, id: &str) -> Result<PathBuf, String> {
        let dir = self.find(workspace, id)?.ok_or("未找到 5.x 对话正文")?;
        let root = fs::canonicalize(&self.root).map_err(|e| format!("工程目录不可用，{e}"))?;
        let dir = fs::canonicalize(dir).map_err(|e| format!("工程会话目录不可用，{e}"))?;
        if dir.parent() != Some(root.as_path()) {
            return Err("工程目录越出 CodeBuddy 会话存储，拒绝写入".into());
        }
        Ok(dir)
    }
}

fn index_files(root: &Path) -> Result<FileIndex, String> {
    let projects = fs::read_dir(root).map_err(|e| format!("无法读取 5.x projects 目录，{e}"))?;
    let mut index = FileIndex::new();
    for project in projects {
        let dir = project.map_err(|e| e.to_string())?.path();
        if !matches!(regular_metadata(&dir), Ok(Some(meta)) if meta.is_dir()) {
            continue;
        }
        for item in fs::read_dir(&dir).map_err(|e| format!("无法扫描原生会话目录，{e}"))?
        {
            let item = item.map_err(|e| e.to_string())?;
            let name = item.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".jsonl")) else {
                continue;
            };
            if safe_session_id(id) && item.file_type().is_ok_and(|ty| ty.is_file()) {
                index
                    .entry(id.to_owned())
                    .and_modify(|v| *v = None)
                    .or_insert_with(|| Some(dir.clone()));
            }
        }
    }
    Ok(index)
}
