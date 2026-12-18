//! Built-in tools exposed to OpenAI-compatible models. Edits are never applied directly: `propose_file_edit` turns a
//! full-file change into a native diff proposal the user accepts or rejects in the chat.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::openai::tool_schema;

pub const READ_FILE: &str = "read_file";
pub const LIST_FILES: &str = "list_files";
pub const SEARCH_FILES: &str = "search_files";
pub const PROPOSE_FILE_EDIT: &str = "propose_file_edit";

pub struct ProposedEdit {
    pub path: PathBuf,
    pub original: String,
    pub proposed: String,
}

pub struct ToolOutcome {
    pub output: String,
    pub edit: Option<ProposedEdit>,
}

pub fn builtin_tools() -> Vec<Value> {
    vec![
        tool_schema(
            READ_FILE,
            "Read a text file from the workspace. Returns numbered lines. Use line ranges for large files.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the workspace root or an absolute path." },
                    "start_line": { "type": "integer", "description": "First line to return (1-based)." },
                    "end_line": { "type": "integer", "description": "Last line to return (inclusive)." }
                },
                "required": ["path"]
            }),
        ),
        tool_schema(
            LIST_FILES,
            "List files and folders in the workspace to discover project structure.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Folder relative to the workspace root. Defaults to the root." },
                    "depth": { "type": "integer", "description": "How many folder levels to list (default 2, max 5)." }
                }
            }),
        ),
        tool_schema(
            SEARCH_FILES,
            "Search workspace files for a case-insensitive text query and return matching paths and line numbers.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Literal text or regex fragment to search for." },
                    "path": { "type": "string", "description": "Optional folder relative to the workspace root." }
                },
                "required": ["query"]
            }),
        ),
        tool_schema(
            PROPOSE_FILE_EDIT,
            "Propose new complete contents for a file. The change opens as a native diff that the user reviews and accepts or rejects; this does not apply the edit itself. Read the file first and provide its full new contents.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path relative to the workspace root or an absolute path." },
                    "content": { "type": "string", "description": "The complete new contents of the file." }
                },
                "required": ["path", "content"]
            }),
        ),
    ]
}

pub fn parse_arguments(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return json!({});
    }
    serde_json::from_str(arguments).unwrap_or_else(|_| json!({}))
}

pub fn resolve_path(root: Option<&Path>, input: &str) -> Result<PathBuf, String> {
    let input = input.trim();
    if input.is_empty() {
        return root.map(Path::to_path_buf).ok_or_else(|| "No workspace folder is open and no path was given.".into());
    }
    let raw = PathBuf::from(input);
    let candidate = if raw.is_absolute() { raw } else { root.map(|root| root.join(&raw)).ok_or_else(|| "No workspace folder is open; pass an absolute path.".to_string())? };
    let normalized = normalize(&candidate);
    if let Some(root) = root {
        let root_norm = normalize(root);
        if !normalized.starts_with(&root_norm) {
            return Err(format!("Path is outside the workspace: {input}"));
        }
    }
    Ok(normalized)
}

fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}

pub fn execute_builtin(name: &str, arguments: &str, root: Option<&Path>) -> Result<ToolOutcome, String> {
    let args = parse_arguments(arguments);
    match name {
        READ_FILE => read_file(&args, root),
        LIST_FILES => list_files(&args, root),
        SEARCH_FILES => search_files(&args, root),
        PROPOSE_FILE_EDIT => propose_edit(&args, root),
        other => Err(format!("Unknown tool {other}")),
    }
}

fn read_file(args: &Value, root: Option<&Path>) -> Result<ToolOutcome, String> {
    let path = resolve_path(root, args["path"].as_str().unwrap_or_default())?;
    let mut text = std::fs::read_to_string(&path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    if text.len() > 400_000 {
        text.truncate(400_000);
        let boundary = text.rfind('\n').unwrap_or(text.len());
        text.truncate(boundary);
    }
    let lines: Vec<&str> = text.lines().collect();
    let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
    let end = args["end_line"].as_u64().map(|line| line as usize).unwrap_or(lines.len()).min(lines.len());
    let mut output = String::new();
    for (index, line) in lines.iter().enumerate() {
        let number = index + 1;
        if number < start || number > end {
            continue;
        }
        output.push_str(&format!("{number:>5}: {line}\n"));
    }
    if start > lines.len() {
        output.push_str("(no lines in that range)\n");
    }
    Ok(ToolOutcome { output, edit: None })
}

fn list_files(args: &Value, root: Option<&Path>) -> Result<ToolOutcome, String> {
    let base = match args["path"].as_str().filter(|path| !path.trim().is_empty()) {
        Some(path) => resolve_path(root, path)?,
        None => root.ok_or("No workspace folder is open.")?.to_path_buf(),
    };
    let depth = args["depth"].as_u64().unwrap_or(2).clamp(0, 5) as usize;
    let mut entries = Vec::new();
    walk(&base, depth, &mut |path, is_dir| {
        if entries.len() >= 300 {
            return false;
        }
        let relative = path.strip_prefix(&base).unwrap_or(path);
        let mut name = relative.to_string_lossy().replace('\\', "/");
        if is_dir {
            name.push('/');
        }
        entries.push(name);
        true
    });
    if entries.len() >= 300 {
        entries.push("… (list truncated; narrow the path)".into());
    }
    Ok(ToolOutcome { output: entries.join("\n"), edit: None })
}

fn search_files(args: &Value, root: Option<&Path>) -> Result<ToolOutcome, String> {
    let query = args["query"].as_str().unwrap_or_default().to_string();
    if query.is_empty() {
        return Err("search_files needs a query".into());
    }
    let query_lower = query.to_lowercase();
    let base = match args["path"].as_str().filter(|path| !path.trim().is_empty()) {
        Some(path) => resolve_path(root, path)?,
        None => root.ok_or("No workspace folder is open.")?.to_path_buf(),
    };
    let mut matches = Vec::new();
    walk(&base, 8, &mut |path, is_dir| {
        if matches.len() >= 80 {
            return false;
        }
        if is_dir {
            return true;
        }
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else { return true };
        if !matches!(extension.to_ascii_lowercase().as_str(), "rs" | "ts" | "tsx" | "js" | "jsx" | "json" | "md" | "txt" | "toml" | "yaml" | "yml" | "css" | "html" | "py" | "go" | "c" | "h" | "cpp" | "java" | "sh" | "ps1" | "cs") {
            return true;
        }
        let Ok(metadata) = std::fs::metadata(path) else { return true };
        if metadata.len() > 2_000_000 {
            return true;
        }
        let Ok(text) = std::fs::read_to_string(path) else { return true };
        let relative = root.map(|root| path.strip_prefix(root).unwrap_or(path)).unwrap_or(path).to_string_lossy().replace('\\', "/");
        for (index, line) in text.lines().enumerate() {
            if line.to_lowercase().contains(&query_lower) {
                matches.push(format!("{relative}:{}: {}", index + 1, line.trim().chars().take(200).collect::<String>()));
                if matches.len() >= 80 {
                    break;
                }
            }
        }
        true
    });
    if matches.is_empty() {
        matches.push("No matches found.".into());
    }
    Ok(ToolOutcome { output: matches.join("\n"), edit: None })
}

fn propose_edit(args: &Value, root: Option<&Path>) -> Result<ToolOutcome, String> {
    let path = resolve_path(root, args["path"].as_str().unwrap_or_default())?;
    let proposed = args["content"].as_str().ok_or("propose_file_edit needs content")?.to_string();
    let original = std::fs::read_to_string(&path).unwrap_or_default();
    if original == proposed {
        return Ok(ToolOutcome { output: format!("No change proposed for {}: the contents are identical.", path.display()), edit: None });
    }
    let summary = format!("Proposed edit for {} ({} → {} bytes). The user will review the diff and accept or reject it.", path.display(), original.len(), proposed.len());
    Ok(ToolOutcome { output: summary, edit: Some(ProposedEdit { path, original, proposed }) })
}

fn walk(dir: &Path, depth: usize, visit: &mut impl FnMut(&Path, bool) -> bool) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else { return true };
    let mut items: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    items.sort();
    for path in items {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
        if matches!(name, ".git" | "node_modules" | "target" | "dist" | "out" | ".next" | "__pycache__" | ".venv") {
            continue;
        }
        let is_dir = path.is_dir();
        if !visit(&path, is_dir) {
            return false;
        }
        if is_dir && depth > 0 && !walk(&path, depth - 1, visit) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_path_stays_inside_the_workspace() {
        let root = Path::new("C:\\work\\proj");
        assert_eq!(resolve_path(Some(root), "src/../README.md").unwrap(), PathBuf::from("C:\\work\\proj\\README.md"));
        assert!(resolve_path(Some(root), "../secret.txt").is_err());
        assert!(resolve_path(Some(root), "D:\\elsewhere\\file.txt").is_err());
        assert!(resolve_path(None, "relative.txt").is_err());
        assert_eq!(resolve_path(None, "C:\\tmp\\file.txt").unwrap(), PathBuf::from("C:\\tmp\\file.txt"));
    }

    #[test]
    fn propose_edit_reports_new_contents_without_writing() {
        let dir = std::env::temp_dir().join(format!("rscode-ai-tools-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("sample.txt");
        std::fs::write(&file, "old").unwrap();
        let outcome = execute_builtin(PROPOSE_FILE_EDIT, r#"{"path":"sample.txt","content":"new"}"#, Some(&dir)).unwrap();
        let edit = outcome.edit.expect("an edit proposal");
        assert_eq!((edit.original.as_str(), edit.proposed.as_str()), ("old", "new"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        let unchanged = execute_builtin(PROPOSE_FILE_EDIT, r#"{"path":"sample.txt","content":"old"}"#, Some(&dir)).unwrap();
        assert!(unchanged.edit.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_and_search_tools_return_content() {
        let dir = std::env::temp_dir().join(format!("rscode-ai-tools-search-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "fn hello() {}\n// needle here\n").unwrap();
        let read = execute_builtin(READ_FILE, r#"{"path":"src/lib.rs","start_line":2,"end_line":2}"#, Some(&dir)).unwrap();
        assert_eq!(read.output.trim(), "2: // needle here");
        let found = execute_builtin(SEARCH_FILES, r#"{"query":"needle"}"#, Some(&dir)).unwrap();
        assert!(found.output.contains("src/lib.rs:2"));
        let listed = execute_builtin(LIST_FILES, r#"{"depth":2}"#, Some(&dir)).unwrap();
        assert!(listed.output.contains("src/lib.rs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_tool_arguments_default_to_empty_object() {
        assert_eq!(parse_arguments(""), json!({}));
        assert_eq!(parse_arguments("not json"), json!({}));
        assert_eq!(parse_arguments(r#"{"a":1}"#), json!({ "a": 1 }));
        assert!(execute_builtin("nope", "{}", None).is_err());
    }
}
