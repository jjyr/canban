use crate::{ChatMessage, ChatSenderKind};

/// Default character budget for the recent conversation summary block during context compaction.
pub const DEFAULT_MAX_SUMMARY_CHARS: usize = 4_000;
/// Default number of recent messages considered during context compaction.
pub const DEFAULT_MAX_RECENT_MESSAGES: usize = 20;

/// Decoupled memory snapshot supplied to [`ContextCompactionBuilder`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactionMemory {
    pub content: String,
    pub revision: u64,
}

/// Deterministically builds a compact prompt preamble (`role_instruction + CompactionMemory + ambient context + bounded recent summary`)
/// used when starting a fresh ACP session or after `New Context`.
#[derive(Clone, Debug, Default)]
pub struct ContextCompactionBuilder {
    role_instruction: String,
    memory: Option<CompactionMemory>,
    ambient_messages: Vec<String>,
    recent_messages: Vec<ChatMessage>,
    max_summary_chars: usize,
    max_recent_messages: usize,
}

impl ContextCompactionBuilder {
    pub fn new(role_instruction: impl Into<String>) -> Self {
        Self {
            role_instruction: role_instruction.into(),
            memory: None,
            ambient_messages: Vec::new(),
            recent_messages: Vec::new(),
            max_summary_chars: DEFAULT_MAX_SUMMARY_CHARS,
            max_recent_messages: DEFAULT_MAX_RECENT_MESSAGES,
        }
    }

    pub fn with_memory<M: Into<CompactionMemory>>(mut self, memory: Option<M>) -> Self {
        self.memory = memory.map(Into::into);
        self
    }

    pub fn with_ambient_messages(mut self, messages: Vec<String>) -> Self {
        self.ambient_messages = messages;
        self
    }

    pub fn with_recent_messages(mut self, messages: Vec<ChatMessage>) -> Self {
        self.recent_messages = messages;
        self
    }

    pub fn with_max_summary_chars(mut self, max_chars: usize) -> Self {
        self.max_summary_chars = max_chars;
        self
    }

    pub fn with_max_recent_messages(mut self, max_messages: usize) -> Self {
        self.max_recent_messages = max_messages;
        self
    }

    /// Build the deterministic compacted context string.
    pub fn build(&self) -> String {
        let mut sections: Vec<String> = Vec::new();

        let role = self.role_instruction.trim();
        if !role.is_empty() {
            sections.push(role.to_owned());
        }

        if let Some(mem) = &self.memory {
            let content = mem.content.trim();
            if !content.is_empty() {
                sections.push(format!(
                    "# Persistent Memory (revision {})\n{}",
                    mem.revision, content
                ));
            }
        }

        let ambient_lines: Vec<&str> = self
            .ambient_messages
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .collect();
        if !ambient_lines.is_empty() {
            sections.push(format!(
                "# Ambient Room Context\n{}",
                ambient_lines.join("\n")
            ));
        }

        let summary = self.build_recent_summary();
        if !summary.is_empty() {
            sections.push(format!("# Recent Conversation Summary\n{summary}"));
        }

        sections.join("\n\n")
    }

    fn build_recent_summary(&self) -> String {
        if self.recent_messages.is_empty()
            || self.max_recent_messages == 0
            || self.max_summary_chars == 0
        {
            return String::new();
        }

        let start = self
            .recent_messages
            .len()
            .saturating_sub(self.max_recent_messages);
        let mut lines: Vec<String> = Vec::new();
        for msg in &self.recent_messages[start..] {
            let Some(preview) = msg.preview_text(280) else {
                continue;
            };
            let speaker = match msg.sender_kind {
                ChatSenderKind::User => "User".to_owned(),
                ChatSenderKind::Bot => format!("Bot({})", msg.sender_id),
                ChatSenderKind::Agent => format!("Agent({})", msg.sender_id),
                ChatSenderKind::System => "System".to_owned(),
                ChatSenderKind::External => msg
                    .external_sender
                    .as_ref()
                    .map(|meta| meta.display_name.clone())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| format!("External({})", msg.sender_id)),
            };
            lines.push(format!(
                "- [#{seq}] {speaker}: {preview}",
                seq = msg.sequence
            ));
        }

        // Retain as many of the most recent lines as fit within `max_summary_chars`.
        let mut kept_rev: Vec<String> = Vec::new();
        let mut used = 0usize;
        for line in lines.into_iter().rev() {
            let line_len = line.chars().count();
            let sep = usize::from(!kept_rev.is_empty());
            if used + sep + line_len <= self.max_summary_chars {
                used += sep + line_len;
                kept_rev.push(line);
            } else if kept_rev.is_empty() {
                let truncated: String = line.chars().take(self.max_summary_chars).collect();
                kept_rev.push(truncated);
                break;
            } else {
                break;
            }
        }
        kept_rev.reverse();
        kept_rev.join("\n")
    }
}
