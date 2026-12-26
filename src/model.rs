//! Domain types, input validation and token-saving output views.

use serde::{Deserialize, Serialize};

/// Maximum number of Unicode scalar values kept in a `brief` preview.
pub const BRIEF_PREVIEW_CHARS: usize = 160;
pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 200;
const MAX_TITLE_CHARS: usize = 200;
const MAX_CONTENT_CHARS: usize = 20_000;
const MAX_TAGS: usize = 32;
const MAX_TAG_CHARS: usize = 64;
const MAX_NAME_CHARS: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Memory {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub author: String,
    #[serde(default)]
    pub pinned: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Open,
    Claimed,
    Completed,
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Open => "open",
            TaskStatus::Claimed => "claimed",
            TaskStatus::Completed => "completed",
            TaskStatus::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(TaskStatus::Open),
            "claimed" => Ok(TaskStatus::Claimed),
            "completed" => Ok(TaskStatus::Completed),
            "cancelled" | "canceled" => Ok(TaskStatus::Cancelled),
            other => Err(format!(
                "invalid status '{other}': expected open, claimed, completed or cancelled"
            )),
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, TaskStatus::Completed | TaskStatus::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub status: TaskStatus,
    pub created_by: String,
    #[serde(default)]
    pub assignee: Option<String>,
    #[serde(default)]
    pub result: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub memories: Vec<Memory>,
    pub tasks: Vec<Task>,
}

impl Snapshot {
    pub fn validate(&self) -> Result<(), String> {
        // Lookups and completion trim caller input before comparing it to stored values.
        for memory in &self.memories {
            validate_snapshot_id("memory", &memory.id)?;
        }
        for task in &self.tasks {
            validate_snapshot_id("task", &task.id)?;
            if let Some(owner) = task.assignee.as_deref() {
                if clean_required_name("assignee", Some(owner))? != owner {
                    return Err("assignee must not have leading or trailing whitespace".into());
                }
            }
            match task.status {
                TaskStatus::Open if task.assignee.is_some() => {
                    return Err("open task cannot have an assignee".into());
                }
                TaskStatus::Claimed | TaskStatus::Completed if task.assignee.is_none() => {
                    return Err(format!(
                        "{} task requires an assignee",
                        task.status.as_str()
                    ));
                }
                _ => {}
            }
            if !task.status.is_terminal() && task.result.is_some() {
                return Err("only terminal tasks can have a result".into());
            }
        }
        Ok(())
    }
}

fn validate_snapshot_id(kind: &str, id: &str) -> Result<(), String> {
    if id.is_empty() || id.trim() != id {
        return Err(format!("{kind} id must be non-empty and trimmed"));
    }
    Ok(())
}

/// Output verbosity. `brief` and `index` reduce LLM context usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Full,
    Brief,
    Index,
}

impl Format {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.map(|v| v.trim().to_ascii_lowercase()) {
            None => Ok(Format::Full),
            Some(v) if v.is_empty() || v == "full" => Ok(Format::Full),
            Some(v) if v == "brief" => Ok(Format::Brief),
            Some(v) if v == "index" => Ok(Format::Index),
            Some(v) => Err(format!(
                "invalid format '{v}': expected full, brief or index"
            )),
        }
    }
}

/// Truncate to at most `max` characters, appending an ellipsis when shortened.
pub fn preview(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max).collect();
    out.push('…');
    out
}

pub fn render_memory(memory: &Memory, format: Format) -> serde_json::Value {
    match format {
        Format::Full => serde_json::to_value(memory).unwrap_or(serde_json::Value::Null),
        Format::Brief => serde_json::json!({
            "id": memory.id,
            "title": memory.title,
            "preview": preview(&memory.content, BRIEF_PREVIEW_CHARS),
            "tags": memory.tags,
            "author": memory.author,
            "pinned": memory.pinned,
            "updated_at": memory.updated_at,
        }),
        Format::Index => serde_json::json!({
            "id": memory.id,
            "title": memory.title,
            "tags": memory.tags,
            "pinned": memory.pinned,
            "updated_at": memory.updated_at,
        }),
    }
}

pub fn render_task(task: &Task, format: Format) -> serde_json::Value {
    match format {
        Format::Full => serde_json::to_value(task).unwrap_or(serde_json::Value::Null),
        Format::Brief => serde_json::json!({
            "id": task.id,
            "title": task.title,
            "preview": preview(&task.description, BRIEF_PREVIEW_CHARS),
            "status": task.status,
            "assignee": task.assignee,
            "updated_at": task.updated_at,
        }),
        Format::Index => serde_json::json!({
            "id": task.id,
            "title": task.title,
            "status": task.status,
            "assignee": task.assignee,
            "updated_at": task.updated_at,
        }),
    }
}

fn char_len(value: &str) -> usize {
    value.chars().count()
}

/// Validate and normalize a required text field.
pub fn clean_required(field: &str, value: &str, max: usize) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("'{field}' must not be empty"));
    }
    if char_len(trimmed) > max {
        return Err(format!("'{field}' exceeds {max} characters"));
    }
    Ok(trimmed.to_string())
}

pub fn clean_optional(
    field: &str,
    value: Option<&str>,
    max: usize,
) -> Result<Option<String>, String> {
    match value.map(str::trim) {
        None | Some("") => Ok(None),
        Some(v) => {
            if char_len(v) > max {
                return Err(format!("'{field}' exceeds {max} characters"));
            }
            Ok(Some(v.to_string()))
        }
    }
}

pub fn clean_title(value: &str) -> Result<String, String> {
    clean_required("title", value, MAX_TITLE_CHARS)
}

pub fn clean_content(value: &str) -> Result<String, String> {
    clean_required("content", value, MAX_CONTENT_CHARS)
}

pub fn clean_description(value: Option<&str>) -> Result<String, String> {
    Ok(clean_optional("description", value, MAX_CONTENT_CHARS)?.unwrap_or_default())
}

pub fn clean_name(field: &str, value: Option<&str>, default: &str) -> Result<String, String> {
    Ok(clean_optional(field, value, MAX_NAME_CHARS)?.unwrap_or_else(|| default.to_string()))
}

pub fn clean_required_name(field: &str, value: Option<&str>) -> Result<String, String> {
    match clean_optional(field, value, MAX_NAME_CHARS)? {
        Some(v) => Ok(v),
        None => Err(format!("'{field}' is required")),
    }
}

pub fn clean_result(value: Option<&str>) -> Result<Option<String>, String> {
    clean_optional("result", value, MAX_CONTENT_CHARS)
}

/// Normalize tags: trim, drop empties, de-duplicate case-insensitively.
pub fn clean_tags(tags: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        if tag.is_empty() {
            continue;
        }
        if char_len(tag) > MAX_TAG_CHARS {
            return Err(format!("tag '{tag}' exceeds {MAX_TAG_CHARS} characters"));
        }
        if !out.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
            if out.len() == MAX_TAGS {
                return Err(format!("at most {MAX_TAGS} tags are allowed"));
            }
            out.push(tag.to_string());
        }
    }
    Ok(out)
}

pub fn clean_limit(limit: Option<u64>) -> Result<usize, String> {
    match limit {
        None => Ok(DEFAULT_LIMIT),
        Some(0) => Err("'limit' must be at least 1".to_string()),
        Some(n) if n > MAX_LIMIT as u64 => Err(format!("'limit' must be at most {MAX_LIMIT}")),
        Some(n) => Ok(n as usize),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_parsing_accepts_known_values_and_rejects_others() {
        assert_eq!(Format::parse(None).unwrap(), Format::Full);
        assert_eq!(Format::parse(Some("")).unwrap(), Format::Full);
        assert_eq!(Format::parse(Some(" FULL ")).unwrap(), Format::Full);
        assert_eq!(Format::parse(Some("Brief")).unwrap(), Format::Brief);
        assert_eq!(Format::parse(Some("index")).unwrap(), Format::Index);
        let err = Format::parse(Some("compact")).unwrap_err();
        assert!(err.contains("invalid format"), "{err}");
    }

    #[test]
    fn preview_is_unicode_safe_and_bounded() {
        let text = "한".repeat(200);
        let p = preview(&text, BRIEF_PREVIEW_CHARS);
        assert_eq!(p.chars().count(), BRIEF_PREVIEW_CHARS + 1);
        assert!(p.ends_with('…'));
        assert_eq!(preview("  short  ", BRIEF_PREVIEW_CHARS), "short");
    }

    #[test]
    fn tags_are_normalized() {
        let tags = vec![" Rust ".into(), "rust".into(), "".into(), "MCP".into()];
        assert_eq!(clean_tags(&tags).unwrap(), vec!["Rust", "MCP"]);
    }

    #[test]
    fn tag_limit_stops_at_the_first_excess_unique_tag() {
        let mut tags: Vec<_> = (0..32).map(|i| format!("tag-{i}")).collect();
        tags.push(" TAG-0 ".into());
        assert_eq!(clean_tags(&tags).unwrap().len(), 32);
        tags.push("extra".into());
        tags.push("x".repeat(MAX_TAG_CHARS + 1));
        assert_eq!(
            clean_tags(&tags).unwrap_err(),
            "at most 32 tags are allowed"
        );
    }

    #[test]
    fn limits_are_validated() {
        assert_eq!(clean_limit(None).unwrap(), DEFAULT_LIMIT);
        assert!(clean_limit(Some(0)).is_err());
        assert!(clean_limit(Some(MAX_LIMIT as u64 + 1)).is_err());
        assert_eq!(clean_limit(Some(5)).unwrap(), 5);
    }
}
