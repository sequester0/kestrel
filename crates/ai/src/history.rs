//! Redacted local Copilot conversation history persistence.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use directories::ProjectDirs;
use kestrel_core::{CoreError, CoreResult, Environment, SavedCopilotConversation};

use crate::redact;

/// File name of the redacted Copilot conversation history document in the app config directory.
pub const COPILOT_HISTORY_FILE: &str = "copilot_history.json";

/// Maximum characters retained for a saved conversation title after secret redaction.
pub const MAX_SAVED_TITLE_CHARS: usize = 60;

/// Maximum number of conversations retained on disk, newest first.
pub const MAX_SAVED_CONVERSATIONS: usize = 30;

/// Maximum number of turns retained per conversation.
pub const MAX_SAVED_TURNS_PER_CONVERSATION: usize = 40;

/// Maximum UTF-8 bytes retained for each saved turn text.
pub const MAX_SAVED_TURN_BYTES: usize = 16 * 1024;

/// Atomically persisted, redacted local Copilot conversation history store.
pub struct CopilotHistoryStore {
    path: Option<PathBuf>,
    lock: Mutex<()>,
}

impl CopilotHistoryStore {
    /// Opens `copilot_history.json` inside the platform configuration directory.
    pub fn open_default() -> Self {
        let path = ProjectDirs::from("dev", "kestrel", "kestrel")
            .map(|dirs| dirs.config_dir().join(COPILOT_HISTORY_FILE));
        if path.is_none() {
            tracing::warn!(
                "configuration directory is unavailable; Copilot history will not be persisted"
            );
        }
        Self::new(path)
    }

    /// Creates a history store backed by an explicit file path.
    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self::new(Some(path.into()))
    }

    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Loads saved conversations, returning an empty list when no valid file exists.
    pub fn load(&self) -> Vec<SavedCopilotConversation> {
        let _guard = self.lock();
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> Vec<SavedCopilotConversation> {
        let Some(path) = self.path.as_deref() else {
            return Vec::new();
        };
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Vec::new();
                }
                match serde_json::from_str::<Vec<SavedCopilotConversation>>(&raw) {
                    Ok(conversations) => conversations,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            path = %path.display(),
                            "could not parse Copilot history; starting empty"
                        );
                        Vec::new()
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    "could not read Copilot history; starting empty"
                );
                Vec::new()
            }
        }
    }

    /// Inserts or replaces a conversation, redacting secrets and enforcing retention caps.
    ///
    /// An unreadable existing history file is reported as an error instead of being overwritten.
    /// A corrupt (unparseable) file is moved to `copilot_history.json.bak` before writing fresh.
    pub fn upsert(&self, conversation: SavedCopilotConversation) -> CoreResult<()> {
        let _guard = self.lock();
        let mut conversations = self.load_for_update_unlocked()?;
        let sanitized = sanitize_conversation(conversation);
        conversations.retain(|existing| existing.id != sanitized.id);
        conversations.push(sanitized);
        conversations
            .sort_by_key(|conversation| std::cmp::Reverse(conversation.updated_at_epoch_ms));
        conversations.truncate(MAX_SAVED_CONVERSATIONS);
        self.save_unlocked(&conversations)
    }

    fn load_for_update_unlocked(&self) -> CoreResult<Vec<SavedCopilotConversation>> {
        let Some(path) = self.path.as_deref() else {
            return Ok(Vec::new());
        };
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        match serde_json::from_str::<Vec<SavedCopilotConversation>>(&raw) {
            Ok(conversations) => Ok(conversations),
            Err(err) => {
                let backup = backup_path_for(path);
                tracing::warn!(
                    error = %err,
                    path = %path.display(),
                    backup = %backup.display(),
                    "could not parse Copilot history; backing up the corrupt file and starting fresh"
                );
                std::fs::rename(path, &backup)?;
                Ok(Vec::new())
            }
        }
    }

    /// Removes the conversation with `id`, if present.
    pub fn delete(&self, id: &str) -> CoreResult<()> {
        let _guard = self.lock();
        let mut conversations = self.load_unlocked();
        let before = conversations.len();
        conversations.retain(|existing| existing.id != id);
        if conversations.len() == before {
            return Ok(());
        }
        self.save_unlocked(&conversations)
    }

    /// Removes every saved conversation.
    pub fn clear(&self) -> CoreResult<()> {
        let _guard = self.lock();
        self.save_unlocked(&[])
    }

    /// Removes every saved conversation scoped to `environment`.
    pub fn clear_environment(&self, environment: Environment) -> CoreResult<()> {
        let _guard = self.lock();
        let mut conversations = self.load_unlocked();
        let before = conversations.len();
        conversations.retain(|existing| existing.environment != environment);
        if conversations.len() == before {
            return Ok(());
        }
        self.save_unlocked(&conversations)
    }

    fn save_unlocked(&self, conversations: &[SavedCopilotConversation]) -> CoreResult<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        write_history_file(path, conversations)
    }
}

fn sanitize_conversation(mut conversation: SavedCopilotConversation) -> SavedCopilotConversation {
    let redacted_title = redact::redact_secrets(&conversation.title);
    conversation.title = cap_title(&redacted_title);
    if conversation.turns.len() > MAX_SAVED_TURNS_PER_CONVERSATION {
        let excess = conversation.turns.len() - MAX_SAVED_TURNS_PER_CONVERSATION;
        conversation.turns.drain(..excess);
    }
    for turn in &mut conversation.turns {
        let redacted = redact::redact_secrets(&turn.text);
        turn.text = cap_turn_text(&redacted);
        turn.tool_summaries = turn
            .tool_summaries
            .iter()
            .map(|summary| redact::redact_secrets(summary))
            .collect();
    }
    conversation
}

fn cap_title(title: &str) -> String {
    let mut chars = title.chars();
    let mut capped: String = chars.by_ref().take(MAX_SAVED_TITLE_CHARS).collect();
    if chars.next().is_some() {
        capped.push('…');
    }
    capped
}

fn cap_turn_text(text: &str) -> String {
    if text.len() <= MAX_SAVED_TURN_BYTES {
        return text.to_string();
    }
    let mut cut = MAX_SAVED_TURN_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text[..cut].to_string()
}

fn backup_path_for(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(COPILOT_HISTORY_FILE);
    path.with_file_name(format!("{file_name}.bak"))
}

fn write_history_file(path: &Path, conversations: &[SavedCopilotConversation]) -> CoreResult<()> {
    let parent = path.parent().ok_or_else(|| {
        CoreError::Internal(format!(
            "Copilot history path has no parent directory: {}",
            path.display()
        ))
    })?;
    std::fs::create_dir_all(parent)?;

    let bytes = serde_json::to_vec_pretty(conversations)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(COPILOT_HISTORY_FILE);
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, path)
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{ChatRole, Environment, SavedCopilotTurn};

    fn sample_turn(role: ChatRole, text: &str) -> SavedCopilotTurn {
        SavedCopilotTurn {
            role,
            text: text.to_string(),
            tool_summaries: Vec::new(),
        }
    }

    fn sample_conversation(id: &str, updated_at_epoch_ms: u64) -> SavedCopilotConversation {
        SavedCopilotConversation {
            id: id.to_string(),
            environment: Environment::Dev,
            title: format!("Conversation {id}"),
            updated_at_epoch_ms,
            turns: vec![
                sample_turn(ChatRole::User, "Hello"),
                sample_turn(ChatRole::Assistant, "Hi there"),
            ],
        }
    }

    fn directory_entries(path: &Path) -> Vec<String> {
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn round_trip_and_atomic_save_leave_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);
        assert!(store.load().is_empty());

        let mut first = sample_conversation("conv-1", 100);
        first.turns[1].tool_summaries = vec!["list_connections (c1) -> 1 connection".to_string()];
        store.upsert(first.clone()).unwrap();

        assert!(path.exists());
        assert_eq!(
            directory_entries(&path),
            vec![COPILOT_HISTORY_FILE.to_string()]
        );
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: Vec<SavedCopilotConversation> = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, vec![first.clone()]);
        assert_eq!(store.load(), vec![first.clone()]);

        let second = sample_conversation("conv-2", 200);
        store.upsert(second.clone()).unwrap();
        assert_eq!(
            directory_entries(&path),
            vec![COPILOT_HISTORY_FILE.to_string()],
            "atomic write must not leave a temp file behind"
        );

        let reloaded = CopilotHistoryStore::with_path(&path);
        assert_eq!(reloaded.load(), vec![second, first]);
    }

    #[test]
    fn redacts_secrets_before_writing_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);

        let conversation = SavedCopilotConversation {
            id: "conv-secret".to_string(),
            environment: Environment::Prod,
            title: "Debug Authorization: Bearer sk-title-secret".to_string(),
            updated_at_epoch_ms: 1,
            turns: vec![
                SavedCopilotTurn {
                    role: ChatRole::User,
                    text: "password=hunter2 connect postgres://user:dbpass@db.internal/app"
                        .to_string(),
                    tool_summaries: vec![
                        "api_key=sk-tool-secret failed".to_string(),
                        "token=abc123 secret=xyz".to_string(),
                    ],
                },
                SavedCopilotTurn {
                    role: ChatRole::Assistant,
                    text: "Use jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.signature".to_string(),
                    tool_summaries: Vec::new(),
                },
            ],
        };
        store.upsert(conversation).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        for secret in [
            "sk-title-secret",
            "hunter2",
            "dbpass",
            "sk-tool-secret",
            "abc123",
            "xyz",
            "eyJhbGciOiJIUzI1NiJ9",
        ] {
            assert!(!raw.contains(secret), "secret leaked to disk: {secret}");
        }
        assert!(raw.contains("[REDACTED]"));

        let loaded = store.load();
        assert!(loaded[0].title.contains("[REDACTED]"));
        assert!(loaded[0].turns[0].text.contains("[REDACTED]"));
        assert!(loaded[0].turns[0].tool_summaries[0].contains("[REDACTED]"));
        assert!(loaded[0].turns[0].tool_summaries[1].contains("[REDACTED]"));
        assert!(loaded[0].turns[1].text.contains("[REDACTED_JWT]"));
    }

    #[test]
    fn caps_conversations_turns_and_turn_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);

        for index in 1..=35u64 {
            store
                .upsert(sample_conversation(&format!("conv-{index}"), index))
                .unwrap();
        }
        let loaded = store.load();
        assert_eq!(loaded.len(), MAX_SAVED_CONVERSATIONS);
        assert_eq!(loaded.first().unwrap().id, "conv-35");
        assert_eq!(loaded.first().unwrap().updated_at_epoch_ms, 35);
        assert_eq!(loaded.last().unwrap().id, "conv-6");

        let mut many_turns = sample_conversation("many-turns", 1_000);
        many_turns.turns = (0..50)
            .map(|index| sample_turn(ChatRole::User, &format!("turn {index}")))
            .collect();
        many_turns.turns[0].text = format!("password=topsecret {}", "a".repeat(20_000));
        many_turns.turns[0].text.push('é');
        many_turns.turns[1].text = "é".repeat(20_000);

        store.upsert(many_turns).unwrap();
        let loaded = store.load();
        let stored = loaded
            .iter()
            .find(|conversation| conversation.id == "many-turns")
            .unwrap();
        assert_eq!(stored.turns.len(), MAX_SAVED_TURNS_PER_CONVERSATION);
        assert_eq!(stored.turns.first().unwrap().text, "turn 10");
        assert_eq!(stored.turns.last().unwrap().text, "turn 49");
        assert!(stored.turns[0].text.len() <= MAX_SAVED_TURN_BYTES);
        assert!(stored.turns[1].text.len() <= MAX_SAVED_TURN_BYTES);
        assert!(
            stored.turns[1]
                .text
                .is_char_boundary(stored.turns[1].text.len())
        );

        let mut long = sample_conversation("long-text", 2_000);
        long.turns = vec![SavedCopilotTurn {
            role: ChatRole::User,
            text: format!("password=secret {}", "x".repeat(20_000)),
            tool_summaries: Vec::new(),
        }];
        store.upsert(long).unwrap();
        let loaded = store.load();
        let stored = loaded
            .iter()
            .find(|conversation| conversation.id == "long-text")
            .unwrap();
        assert!(stored.turns[0].text.len() <= MAX_SAVED_TURN_BYTES);
        assert!(stored.turns[0].text.starts_with("password=[REDACTED]"));
        assert!(!stored.turns[0].text.contains("secret "));
    }

    #[test]
    fn delete_removes_one_conversation_and_clear_removes_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);

        store.upsert(sample_conversation("conv-1", 100)).unwrap();
        store.upsert(sample_conversation("conv-2", 200)).unwrap();
        store.upsert(sample_conversation("conv-3", 300)).unwrap();

        store.delete("conv-2").unwrap();
        let loaded = store.load();
        assert_eq!(
            loaded.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            vec!["conv-3", "conv-1"]
        );
        // Deleting a missing id is a harmless no-op.
        store.delete("missing").unwrap();
        assert_eq!(store.load().len(), 2);

        store.clear().unwrap();
        assert!(store.load().is_empty());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.trim(), "[]");
        assert_eq!(
            directory_entries(&path),
            vec![COPILOT_HISTORY_FILE.to_string()]
        );
    }

    #[test]
    fn corrupt_history_file_loads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        std::fs::write(&path, "{ not json").unwrap();
        let store = CopilotHistoryStore::with_path(&path);
        assert!(store.load().is_empty());
    }

    #[test]
    fn redacts_title_before_truncating_secret_straddling_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);
        let title = "Why can't I connect to postgres://kestrel_admin:S3cretPassw0rd@db/app";
        let conversation = SavedCopilotConversation {
            id: "conv-title-secret".to_string(),
            environment: Environment::Dev,
            title: title.to_string(),
            updated_at_epoch_ms: 1,
            turns: vec![sample_turn(ChatRole::User, title)],
        };
        store.upsert(conversation).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("S3cretPassw0rd") && !raw.contains("S3cretPassw0"),
            "url password leaked to disk: {raw}"
        );
        let loaded = store.load();
        assert!(!loaded[0].title.contains("S3cretPassw0"));
        assert!(loaded[0].title.contains("[REDACTED]"));
        assert!(loaded[0].title.chars().count() <= MAX_SAVED_TITLE_CHARS + 1);
    }

    #[test]
    fn truncates_long_titles_utf8_safely_after_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);
        let title = format!("{}ébc", "a".repeat(MAX_SAVED_TITLE_CHARS - 1));
        let conversation = SavedCopilotConversation {
            id: "conv-long-title".to_string(),
            environment: Environment::Dev,
            title,
            updated_at_epoch_ms: 1,
            turns: Vec::new(),
        };
        store.upsert(conversation).unwrap();
        let loaded = store.load();
        let saved_title = &loaded[0].title;
        assert_eq!(saved_title.chars().count(), MAX_SAVED_TITLE_CHARS + 1);
        assert!(saved_title.ends_with("é…"));
    }

    #[test]
    #[cfg(unix)]
    fn history_file_is_created_with_private_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);
        store
            .upsert(sample_conversation("conv-private", 1))
            .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn upsert_refuses_to_overwrite_unreadable_history_file() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at the history path makes `read_to_string` fail with a non-NotFound I/O
        // error; upsert must return that error and leave the path intact.
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        std::fs::create_dir(&path).unwrap();
        let store = CopilotHistoryStore::with_path(&path);
        let result = store.upsert(sample_conversation("conv-fail", 1));
        assert!(result.is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn upsert_backs_up_corrupt_history_and_writes_fresh_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        std::fs::write(&path, "{ not json").unwrap();
        let store = CopilotHistoryStore::with_path(&path);
        let conversation = sample_conversation("conv-fresh", 10);
        store.upsert(conversation.clone()).unwrap();

        let backup = path.with_file_name("copilot_history.json.bak");
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), "{ not json");
        assert_eq!(store.load(), vec![conversation]);
    }

    #[test]
    fn clear_environment_only_removes_matching_conversations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(COPILOT_HISTORY_FILE);
        let store = CopilotHistoryStore::with_path(&path);
        let mut dev = sample_conversation("conv-dev", 1);
        dev.environment = Environment::Dev;
        let mut test = sample_conversation("conv-test", 2);
        test.environment = Environment::Test;
        let mut prod = sample_conversation("conv-prod", 3);
        prod.environment = Environment::Prod;
        store.upsert(dev.clone()).unwrap();
        store.upsert(test.clone()).unwrap();
        store.upsert(prod.clone()).unwrap();

        store.clear_environment(Environment::Test).unwrap();
        assert_eq!(store.load(), vec![prod, dev]);
    }
}
