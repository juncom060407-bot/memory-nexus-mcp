//! Crash-safe persistence and the shared in-memory state.
//!
//! Concurrency: readers share a `tokio::sync::RwLock` read guard; only
//! mutations take the write guard. Mutations are applied to a copy first,
//! persisted on a blocking thread, and published at rename. A later failure
//! to sync the directory leaves the new snapshot visible but durability uncertain.
//!
//! Persistence: the snapshot is streamed with a `BufWriter` into a temporary
//! file in the same directory, flushed and `fsync`ed, then atomically renamed
//! over the previous file, and finally the directory itself is `fsync`ed.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::model::*;

pub const STATE_FILE: &str = "nexus-state.json";
pub const SUMMARY_FILE: &str = "MEMORY_SUMMARY.md";
pub const LOCK_FILE: &str = ".nexus.lock";
const SUMMARY_RECENT: usize = 50;

#[derive(Debug)]
pub enum StoreError {
    Invalid(String),
    NotFound(String),
    Conflict(String),
    Io(String),
    DurabilityUncertain(io::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::DurabilityUncertain(e) => write!(
                f,
                "state already replaced, durability uncertain: directory sync failed: {e}"
            ),
            StoreError::Invalid(m)
            | StoreError::NotFound(m)
            | StoreError::Conflict(m)
            | StoreError::Io(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<String> for StoreError {
    fn from(value: String) -> Self {
        StoreError::Invalid(value)
    }
}

type StoreResult<T> = Result<T, StoreError>;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_id(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

#[derive(Debug, Default)]
pub struct RememberInput {
    pub title: String,
    pub content: String,
    pub tags: Vec<String>,
    pub author: Option<String>,
    pub pinned: bool,
}

#[derive(Debug, Default)]
pub struct SearchInput {
    pub query: Option<String>,
    pub tag: Option<String>,
    pub limit: Option<u64>,
    pub format: Format,
}

#[derive(Debug, Default)]
pub struct TaskInput {
    pub action: String,
    pub id: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub agent: Option<String>,
    pub result: Option<String>,
    pub status: Option<String>,
    pub limit: Option<u64>,
    pub format: Format,
}

pub struct Store {
    data_dir: PathBuf,
    state: Arc<RwLock<Arc<Snapshot>>>,
    lock: Arc<File>,
}

impl Store {
    /// Open (or create) the data directory, acquire an exclusive process lock,
    /// and load the persisted snapshot.
    pub fn open(data_dir: impl Into<PathBuf>) -> io::Result<Self> {
        let data_dir = data_dir.into();
        prepare_data_dir(&data_dir)?;
        let lock = acquire_dir_lock(&data_dir)?;
        let path = data_dir.join(STATE_FILE);
        let state = match fs::read(&path) {
            // Serde also accepts positional arrays for structs. Require named fields.
            Ok(bytes) if !bytes.trim_ascii_start().starts_with(b"{") => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected a JSON object in {}", path.display()),
                ));
            }
            Ok(bytes) => serde_json::from_slice::<Snapshot>(&bytes).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("cannot parse {}: {e}", path.display()),
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Snapshot::default(),
            Err(e) => return Err(e),
        };
        state.validate().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid snapshot {}: {e}", path.display()),
            )
        })?;
        Ok(Self {
            data_dir,
            state: Arc::new(RwLock::new(Arc::new(state))),
            lock: Arc::new(lock),
        })
    }

    /// Number of stored memories and tasks.
    pub async fn counts(&self) -> (usize, usize) {
        let state = self.state.read().await;
        (state.memories.len(), state.tasks.len())
    }

    async fn commit<T>(
        &self,
        mutate: impl FnOnce(&mut Snapshot) -> StoreResult<T>,
    ) -> StoreResult<T> {
        self.commit_with_sync(mutate, sync_dir).await
    }

    async fn commit_with_sync<T>(
        &self,
        mutate: impl FnOnce(&mut Snapshot) -> StoreResult<T>,
        sync: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
    ) -> StoreResult<T> {
        let mut guard = self.state.clone().write_owned().await;
        let mut next = (**guard).clone();
        let out = mutate(&mut next)?;
        let next = Arc::new(next);
        let dir = self.data_dir.clone();
        let lock = Arc::clone(&self.lock);
        tokio::task::spawn_blocking(move || {
            // Both locks must outlive a cancelled caller, even if it owned the last Store.
            let _lock = lock;
            replace_json(&dir.join(STATE_FILE), next.as_ref())
                .map_err(|e| StoreError::Io(format!("failed to persist state: {e}")))?;
            // Rename makes the new snapshot visible, even if directory sync fails.
            *guard = next;
            sync(&dir).map_err(StoreError::DurabilityUncertain)?;
            if let Err(e) = atomic_write_text(&dir.join(SUMMARY_FILE), &render_summary(&guard)) {
                eprintln!("warning: failed to refresh {SUMMARY_FILE}: {e}");
            }
            Ok::<(), StoreError>(())
        })
        .await
        .map_err(|e| StoreError::Io(format!("persistence task failed: {e}")))??;
        Ok(out)
    }

    // ----- memories -----------------------------------------------------

    pub async fn remember(&self, input: RememberInput) -> StoreResult<Value> {
        let title = clean_title(&input.title)?;
        let content = clean_content(&input.content)?;
        let tags = clean_tags(&input.tags)?;
        let author = clean_name("author", input.author.as_deref(), "anonymous")?;
        let ts = now();
        let memory = Memory {
            id: new_id("mem"),
            title,
            content,
            tags,
            author,
            pinned: input.pinned,
            created_at: ts.clone(),
            updated_at: ts,
        };
        self.commit(|state| {
            state.memories.push(memory.clone());
            Ok(json!({ "saved": true, "memory": memory }))
        })
        .await
    }

    pub async fn recall(&self, limit: Option<u64>, format: Format) -> StoreResult<Value> {
        let limit = clean_limit(limit)?;
        let state = self.state.read().await;
        let selected = select_recall(&state.memories, limit);
        let items: Vec<Value> = selected.iter().map(|m| render_memory(m, format)).collect();
        Ok(json!({
            "count": items.len(),
            "total": state.memories.len(),
            "memories": items,
        }))
    }

    pub async fn search(&self, input: SearchInput) -> StoreResult<Value> {
        let limit = clean_limit(input.limit)?;
        let query = input
            .query
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(str::to_lowercase);
        let tag = input
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_lowercase);
        if query.is_none() && tag.is_none() {
            return Err(StoreError::Invalid(
                "provide 'query', 'tag' or both".to_string(),
            ));
        }
        let state = self.state.read().await;
        let mut matches: Vec<&Memory> = state
            .memories
            .iter()
            .filter(|m| {
                let tag_ok = tag
                    .as_ref()
                    .is_none_or(|t| m.tags.iter().any(|x| x.to_lowercase() == *t));
                let query_ok = query.as_ref().is_none_or(|q| {
                    m.title.to_lowercase().contains(q)
                        || m.content.to_lowercase().contains(q)
                        || m.tags.iter().any(|x| x.to_lowercase().contains(q))
                });
                tag_ok && query_ok
            })
            .collect();
        matches.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        let total = matches.len();
        let items: Vec<Value> = matches
            .iter()
            .take(limit)
            .map(|m| render_memory(m, input.format))
            .collect();
        Ok(json!({ "count": items.len(), "matched": total, "memories": items }))
    }

    pub async fn pin(&self, id: &str, pinned: bool) -> StoreResult<Value> {
        let id = id.trim().to_string();
        if id.is_empty() {
            return Err(StoreError::Invalid("'id' is required".to_string()));
        }
        self.commit(|state| {
            let memory = state
                .memories
                .iter_mut()
                .find(|m| m.id == id)
                .ok_or_else(|| StoreError::NotFound(format!("memory '{id}' not found")))?;
            memory.pinned = pinned;
            memory.updated_at = now();
            Ok(json!({ "memory": memory.clone() }))
        })
        .await
    }

    // ----- task board ---------------------------------------------------

    pub async fn board_task(&self, input: TaskInput) -> StoreResult<Value> {
        match input.action.trim().to_ascii_lowercase().as_str() {
            "create" => self.task_create(input).await,
            "claim" => self.task_claim(input).await,
            "complete" => self.task_complete(input).await,
            "cancel" => self.task_cancel(input).await,
            "list" => self.task_list(input).await,
            "get" => self.task_get(input).await,
            other => Err(StoreError::Invalid(format!(
                "invalid action '{other}': expected create, claim, complete, cancel, list or get"
            ))),
        }
    }

    async fn task_create(&self, input: TaskInput) -> StoreResult<Value> {
        let title = clean_title(input.title.as_deref().unwrap_or(""))?;
        let description = clean_description(input.description.as_deref())?;
        let created_by = clean_name("agent", input.agent.as_deref(), "anonymous")?;
        let ts = now();
        let task = Task {
            id: new_id("task"),
            title,
            description,
            status: TaskStatus::Open,
            created_by,
            assignee: None,
            result: None,
            created_at: ts.clone(),
            updated_at: ts,
        };
        self.commit(|state| {
            state.tasks.push(task.clone());
            Ok(json!({ "task": render_task(&task, input.format) }))
        })
        .await
    }

    async fn task_claim(&self, input: TaskInput) -> StoreResult<Value> {
        let id = required_id(input.id.as_deref())?;
        let agent = clean_required_name("agent", input.agent.as_deref())?;
        self.commit(|state| {
            let task = find_task_mut(state, &id)?;
            match task.status {
                TaskStatus::Open => {}
                TaskStatus::Claimed => {
                    let owner = task.assignee.as_deref().unwrap_or("another agent");
                    return Err(StoreError::Conflict(format!(
                        "task '{id}' is already claimed by {owner}"
                    )));
                }
                other => {
                    return Err(StoreError::Conflict(format!(
                        "task '{id}' is {} and cannot be claimed",
                        other.as_str()
                    )));
                }
            }
            task.status = TaskStatus::Claimed;
            task.assignee = Some(agent);
            task.updated_at = now();
            Ok(json!({ "task": render_task(task, input.format) }))
        })
        .await
    }

    async fn task_complete(&self, input: TaskInput) -> StoreResult<Value> {
        let id = required_id(input.id.as_deref())?;
        let agent = clean_optional("agent", input.agent.as_deref(), 100)?;
        let result = clean_result(input.result.as_deref())?;
        self.commit(|state| {
            let task = find_task_mut(state, &id)?;
            if task.status != TaskStatus::Claimed {
                return Err(StoreError::Conflict(format!(
                    "task '{id}' is {} and cannot be completed (only claimed tasks can be completed)",
                    task.status.as_str()
                )));
            }
            if let Some(owner) = task.assignee.as_deref() {
                match agent.as_deref() {
                    Some(caller) if caller == owner => {}
                    Some(_) | None => {
                        return Err(StoreError::Conflict(format!(
                            "task '{id}' is claimed by {owner}; only the assignee can complete it"
                        )));
                    }
                }
            }
            task.status = TaskStatus::Completed;
            if result.is_some() {
                task.result = result;
            }
            task.updated_at = now();
            Ok(json!({ "task": render_task(task, input.format) }))
        })
        .await
    }

    async fn task_cancel(&self, input: TaskInput) -> StoreResult<Value> {
        let id = required_id(input.id.as_deref())?;
        let reason = clean_result(input.result.as_deref())?;
        self.commit(|state| {
            let task = find_task_mut(state, &id)?;
            if task.status.is_terminal() {
                return Err(StoreError::Conflict(format!(
                    "task '{id}' is already {}",
                    task.status.as_str()
                )));
            }
            task.status = TaskStatus::Cancelled;
            if reason.is_some() {
                task.result = reason;
            }
            task.updated_at = now();
            Ok(json!({ "task": render_task(task, input.format) }))
        })
        .await
    }

    async fn task_list(&self, input: TaskInput) -> StoreResult<Value> {
        let limit = clean_limit(input.limit)?;
        let status = match input.status.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(s) => Some(TaskStatus::parse(s)?),
        };
        let state = self.state.read().await;
        let mut tasks: Vec<&Task> = state
            .tasks
            .iter()
            .filter(|t| status.is_none_or(|s| t.status == s))
            .collect();
        tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let matched = tasks.len();
        let items: Vec<Value> = tasks
            .iter()
            .take(limit)
            .map(|t| render_task(t, input.format))
            .collect();
        Ok(json!({ "count": items.len(), "matched": matched, "tasks": items }))
    }

    async fn task_get(&self, input: TaskInput) -> StoreResult<Value> {
        let id = required_id(input.id.as_deref())?;
        let state = self.state.read().await;
        let task = state
            .tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or_else(|| StoreError::NotFound(format!("task '{id}' not found")))?;
        Ok(json!({ "task": render_task(task, input.format) }))
    }
}

fn required_id(id: Option<&str>) -> StoreResult<String> {
    match id.map(str::trim) {
        Some(v) if !v.is_empty() => Ok(v.to_string()),
        _ => Err(StoreError::Invalid("'id' is required".to_string())),
    }
}

fn find_task_mut<'a>(state: &'a mut Snapshot, id: &str) -> StoreResult<&'a mut Task> {
    state
        .tasks
        .iter_mut()
        .find(|t| t.id == id)
        .ok_or_else(|| StoreError::NotFound(format!("task '{id}' not found")))
}

/// Pinned memories first (newest first), then the most recent unpinned ones.
pub fn select_recall(memories: &[Memory], limit: usize) -> Vec<&Memory> {
    let mut pinned: Vec<&Memory> = memories.iter().filter(|m| m.pinned).collect();
    let mut recent: Vec<&Memory> = memories.iter().filter(|m| !m.pinned).collect();
    pinned.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    recent.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    pinned.into_iter().chain(recent).take(limit).collect()
}

/// Create the data directory if needed and verify it is writable.
pub fn prepare_data_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }
    if !dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        ));
    }
    let probe = dir.join(format!(".write-probe-{}", Uuid::new_v4().simple()));
    File::create(&probe)?;
    fs::remove_file(&probe)?;
    Ok(())
}

fn create_private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Write `value` to `path` atomically and durably.
pub fn atomic_write_json<T: serde::Serialize>(path: &Path, value: &T) -> io::Result<()> {
    replace_json(path, value)?;
    sync_dir(path.parent().unwrap_or_else(|| Path::new(".")))
}

fn replace_json<T: serde::Serialize>(path: &Path, value: &T) -> io::Result<()> {
    replace_file(path, |writer| {
        serde_json::to_writer_pretty(&mut *writer, value).map_err(io::Error::other)?;
        writer.write_all(b"\n")
    })
}

fn atomic_write_text(path: &Path, text: &str) -> io::Result<()> {
    replace_file(path, |writer| writer.write_all(text.as_bytes()))?;
    sync_dir(path.parent().unwrap_or_else(|| Path::new(".")))
}

// Return immediately after rename so the caller can publish before syncing.
fn replace_file(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.tmp", Uuid::new_v4().simple()));
    let result = (|| {
        let mut writer = BufWriter::new(create_private_file(&tmp)?);
        write(&mut writer)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

fn acquire_dir_lock(dir: &Path) -> io::Result<File> {
    let lock_path = dir.join(LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!(
                "data directory {} is already locked by another process ({})",
                dir.display(),
                lock_path.display()
            ),
        )),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Human-readable Markdown snapshot of the shared state.
pub fn render_summary(state: &Snapshot) -> String {
    let mut out = String::new();
    out.push_str("# Memory Nexus Summary\n\n");
    out.push_str(&format!("_Generated: {}_\n\n", now()));
    out.push_str(&format!(
        "- Memories: {} ({} pinned)\n- Tasks: {}\n\n",
        state.memories.len(),
        state.memories.iter().filter(|m| m.pinned).count(),
        state.tasks.len()
    ));

    out.push_str("## Pinned memories\n\n");
    let pinned: Vec<&Memory> = select_recall(&state.memories, usize::MAX)
        .into_iter()
        .filter(|m| m.pinned)
        .collect();
    if pinned.is_empty() {
        out.push_str("_None_\n");
    }
    for m in pinned {
        out.push_str(&format!(
            "- **{}** (`{}`, by {}) — {}\n",
            one_line(&m.title),
            m.id,
            one_line(&m.author),
            preview(&one_line(&m.content), BRIEF_PREVIEW_CHARS)
        ));
    }

    out.push_str("\n## Recent memories\n\n");
    let mut recent: Vec<&Memory> = state.memories.iter().filter(|m| !m.pinned).collect();
    recent.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    if recent.is_empty() {
        out.push_str("_None_\n");
    }
    for m in recent.into_iter().take(SUMMARY_RECENT) {
        let tags = if m.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", m.tags.join(", "))
        };
        out.push_str(&format!(
            "- **{}**{} (`{}`, by {}, {}) — {}\n",
            one_line(&m.title),
            tags,
            m.id,
            one_line(&m.author),
            m.created_at,
            preview(&one_line(&m.content), BRIEF_PREVIEW_CHARS)
        ));
    }

    out.push_str("\n## Task board\n\n");
    if state.tasks.is_empty() {
        out.push_str("_None_\n");
    }
    let mut tasks: Vec<&Task> = state.tasks.iter().collect();
    tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    for t in tasks {
        let assignee = t
            .assignee
            .as_deref()
            .map(|a| format!(", assignee: {}", one_line(a)))
            .unwrap_or_default();
        out.push_str(&format!(
            "- [{}] **{}** (`{}`, by {}{})\n",
            t.status.as_str(),
            one_line(&t.title),
            t.id,
            one_line(&t.created_by),
            assignee
        ));
    }
    out
}

pub type SharedStore = Arc<Store>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    async fn seeded_store(dir: &Path) -> Store {
        let store = Store::open(dir).unwrap();
        store
            .remember(RememberInput {
                title: "Test".into(),
                content: "Saved".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
    }

    fn pin_first(snapshot: &mut Snapshot) -> StoreResult<()> {
        snapshot.memories[0].pinned = true;
        Ok(())
    }

    #[tokio::test]
    async fn failed_rename_does_not_publish_the_mutation() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let store = Store::open(&dir).unwrap();
        fs::create_dir(dir.join(STATE_FILE)).unwrap();
        let err = store
            .remember(RememberInput {
                title: "Test".into(),
                content: "Unsaved".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::Io(_)));
        assert_eq!(store.counts().await, (0, 0));
        assert!(dir.join(STATE_FILE).is_dir());
        assert!(!dir.join(SUMMARY_FILE).exists());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn failed_directory_sync_preserves_renamed_snapshot() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let store = seeded_store(&dir).await;
        let err = store
            .commit_with_sync(pin_first, |_| {
                Err(io::Error::other("injected sync failure"))
            })
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::DurabilityUncertain(_)));
        let disk: Snapshot =
            serde_json::from_slice(&fs::read(dir.join(STATE_FILE)).unwrap()).unwrap();
        assert!(disk.memories[0].pinned);
        assert_eq!(**store.state.read().await, disk);
        drop(store);
        let reopened = Store::open(&dir).unwrap();
        assert_eq!(**reopened.state.read().await, disk);
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cancelled_save_keeps_process_lock_until_worker_finishes() {
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = seeded_store(&dir).await;
            let (paused, ready) = tokio::sync::oneshot::channel();
            let resume = Arc::new(Barrier::new(2));
            let worker = Arc::clone(&resume);
            let caller = tokio::spawn(async move {
                store
                    .commit_with_sync(pin_first, move |dir| {
                        paused.send(()).unwrap();
                        worker.wait();
                        sync_dir(dir)
                    })
                    .await
            });
            ready.await.unwrap();
            caller.abort();
            let cancelled = caller.await;
            let reopen = Store::open(&dir);
            resume.wait();
            assert!(cancelled.unwrap_err().is_cancelled());
            assert_eq!(reopen.err().unwrap().kind(), io::ErrorKind::WouldBlock);
        });
        // Runtime shutdown waits for the detached blocking worker.
        drop(runtime);
        let reopened = Store::open(&dir).unwrap();
        assert!(reopened.state.blocking_read().memories[0].pinned);
        drop(reopened);
        fs::remove_dir_all(dir).unwrap();
    }
}
