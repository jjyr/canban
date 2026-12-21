use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkspaceDirEntry {
    pub name: String,
    pub path: String,
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkspaceDirList {
    pub directory: String,
    pub entries: Vec<WorkspaceDirEntry>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkspaceFileMatch {
    pub path: String,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkspaceFile {
    pub path: String,
    pub text: String,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct WorkspaceFileChunk {
    pub path: String,
    pub offset: u64,
    pub next_offset: u64,
    pub total_size: u64,
    pub version: String,
    pub data_base64: String,
    pub eof: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceFileSave {
    Saved { revision: String },
    Changed { file: WorkspaceFile },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WorkspaceFileSaveAs {
    Saved { file: WorkspaceFile },
    Exists { path: String },
}
