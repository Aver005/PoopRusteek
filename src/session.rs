use crate::config::Config;
use crate::error::AppResult;
use crate::provider::ChatMessage;
use serde::{Deserialize, Serialize};

pub const SESSION_VERSION: i32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub version: i32,
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub workspace_root: String,
    pub model_type: String,
    pub messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tag: Option<String>,
    /// Короткий заголовок из служебной модели (`[roles] title`). Нет его —
    /// список берёт запасной `derive_title`. Старые файлы читаются без поля.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The DeepSeek-side (remote) session id this local file last
    /// successfully synced with, so a future load can try to continue the
    /// same server-side thread instead of silently starting a new one.
    /// `None` if no turn has completed yet, or after the remote side was
    /// confirmed gone (see `broken`).
    #[serde(default)]
    pub provider_session_id: Option<String>,
    /// Last known DeepSeek `parent_message_id` for `provider_session_id`,
    /// needed to keep replies attached to the right thread branch on resume.
    #[serde(default)]
    pub provider_parent_message_id: Option<i64>,
    /// Set once a previously-linked remote session is confirmed unreachable
    /// (deleted/expired upstream). Surfaced in `/sessions` as a flagged
    /// entry; loading it again replays local history into a fresh remote
    /// session rather than re-checking a link already known dead.
    #[serde(default)]
    pub broken: bool,
    /// Где беседа остановилась в шлюзе. Нужен, чтобы после перезапуска не отдать чужие
    /// подписи вызовов другому аккаунту; старые файлы читаются без поля.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_state: Option<crate::gateway::state::RouteState>,
}

/// What a save knows about the provider's server-side session.
///
/// Three-state in spirit, two variants in code, because `Option` was read
/// wrong once already: `session_identity() == None` means **"this run never
/// established a session"**, not "no link exists" — and writing that `None`
/// through to disk erased the live link of a healthy session (a run against
/// an expired token was enough). Same defect as
/// [`crate::provider::SessionLiveness`], one floor down.
///
/// Deliberately erasing a link is a different act and has a different door:
/// rewrite the whole [`Session`] (`provider_session_id: None`) and store it
/// with [`save_local`], the way `App::finalize_broken_session` does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RemoteLink {
    /// The run rode a known server-side session — record it.
    Established {
        session_id: String,
        parent_message_id: Option<i64>,
    },
    /// The run learned nothing about the link. Whatever is already on disk
    /// stands.
    #[default]
    Unknown,
}

impl RemoteLink {
    /// From what `LLMProvider::session_identity()` reports. `None` is
    /// [`RemoteLink::Unknown`] — never "there is no link".
    pub fn from_identity(identity: Option<(String, Option<i64>)>) -> Self {
        match identity {
            Some((session_id, parent_message_id)) => Self::Established {
                session_id,
                parent_message_id,
            },
            None => Self::Unknown,
        }
    }

    /// Did a run actually establish a link? A live link is also proof the
    /// remote side works, which is what clears a stale `broken` flag.
    pub fn is_established(&self) -> bool {
        matches!(self, Self::Established { .. })
    }
}

/// Non-identity fields of [`Session`] that `save_session` needs but doesn't
/// derive from its other arguments — bundled so that function doesn't grow a
/// new positional parameter (and every call site) each time one more of
/// these is added.
#[derive(Debug, Clone, Default)]
pub struct SessionMeta {
    pub tag: Option<String>,
    pub broken: bool,
    pub remote: RemoteLink,
    /// Цель шлюза на момент сохранения; `None` — не знаем, прежнее значение остаётся.
    pub route: Option<crate::gateway::state::RouteState>,
    /// Заголовок чата; `None` — не знаем, сохранённый в файле остаётся.
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub workspace_root: String,
    pub message_count: usize,
    pub title: String,
    pub model_type: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub broken: bool,
}

pub fn create_session_id() -> String {
    let now = chrono::Utc::now();
    let ts = now.format("%Y-%m-%dT%H-%M-%S-%3fZ").to_string();
    let uuid_string = uuid::Uuid::new_v4().to_string();
    let suffix = uuid_string.split('-').next().unwrap_or("abc123");
    format!("{ts}-{suffix}")
}

pub fn save_session(
    id: &str,
    created_at: &str,
    messages: &[ChatMessage],
    config: &Config,
    workspace_root: &str,
    meta: &SessionMeta,
) -> AppResult<()> {
    let dir = Config::sessions_dir();
    std::fs::create_dir_all(&dir)?;

    let path = dir.join(format!("{id}.json"));
    // «Не знаю» не имеет права затирать то, что уже сохранено: иначе прогон,
    // который не завёл серверной сессии (упал на токене, например), стирает
    // связь здоровой сессии, и следующий `--resume` подхватывать уже нечего.
    // Файл читается не больше раза и только если что-то из трёх полей неизвестно.
    let stored = std::cell::LazyCell::new(|| read_stored(&path));
    let (provider_session_id, provider_parent_message_id) = match &meta.remote {
        RemoteLink::Established {
            session_id,
            parent_message_id,
        } => (Some(session_id.clone()), *parent_message_id),
        RemoteLink::Unknown => (
            stored.provider_session_id.clone(),
            stored.provider_parent_message_id,
        ),
    };

    let now = chrono::Utc::now().to_rfc3339();
    let session = Session {
        version: SESSION_VERSION,
        id: id.to_string(),
        created_at: created_at.to_string(),
        updated_at: now,
        workspace_root: workspace_root.to_string(),
        model_type: config.provider.model.clone(),
        messages: messages.to_vec(),
        tag: meta.tag.clone(),
        provider_session_id,
        provider_parent_message_id,
        broken: meta.broken,
        route_state: meta.route.clone().or_else(|| stored.route_state.clone()),
        title: meta.title.clone().or_else(|| stored.title.clone()),
    };

    let json = serde_json::to_string_pretty(&session)?;
    crate::util::atomic_write(&path, json.as_bytes())?;
    Ok(())
}

/// Что уже лежит в файле сессии и не должно теряться от сохранения, которое этого не знает:
/// связь с серверной сессией, цель шлюза, заголовок. Весь транскрипт разбирать незачем.
#[derive(Deserialize, Default)]
struct Stored {
    #[serde(default)]
    provider_session_id: Option<String>,
    #[serde(default)]
    provider_parent_message_id: Option<i64>,
    #[serde(default)]
    route_state: Option<crate::gateway::state::RouteState>,
    #[serde(default)]
    title: Option<String>,
}

/// Отсутствие файла или нечитаемый файл — не ошибка: сохранять надо в любом случае,
/// просто переносить нечего.
fn read_stored(path: &std::path::Path) -> Stored {
    let Ok(json) = std::fs::read_to_string(path) else {
        return Stored::default();
    };
    serde_json::from_str(&json).unwrap_or_else(|error| {
        tracing::warn!("could not read the stored session fields from {path:?}: {error}");
        Stored::default()
    })
}

pub fn load_local(id: &str, _config: &Config) -> AppResult<Session> {
    let dir = Config::sessions_dir();
    let path = dir.join(format!("{id}.json"));
    if !path.exists() {
        return Err(crate::error::AppError::SessionNotFound(id.to_string()));
    }
    let json = std::fs::read_to_string(&path)?;
    let session: Session = serde_json::from_str(&json)?;
    if session.version != SESSION_VERSION {
        return Err(crate::error::AppError::Custom(format!(
            "session format v{} is not supported by this build (expected v{SESSION_VERSION})",
            session.version
        )));
    }
    Ok(session)
}

pub fn list_sessions() -> AppResult<Vec<SessionSummary>> {
    let dir = Config::sessions_dir();
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut sessions: Vec<SessionSummary> = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let json = match std::fs::read_to_string(&path) {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!("Failed to read session file {}: {e}", path.display());
                continue;
            }
        };
        let session: Session = match serde_json::from_str(&json) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("Failed to parse session file {}: {e}", path.display());
                continue;
            }
        };
        let title = session
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| derive_title(&session.messages));
        sessions.push(SessionSummary {
            id: session.id,
            created_at: session.created_at,
            updated_at: session.updated_at,
            workspace_root: session.workspace_root,
            message_count: session.messages.len(),
            title,
            model_type: session.model_type,
            tag: session.tag,
            broken: session.broken,
        });
    }

    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    Ok(sessions)
}

/// Does a locally stored session file exist for this id? Cheaper than
/// `load_local` (no read/parse) and indifferent to version mismatches —
/// `/delete` must offer to remove even files this build can't load.
pub fn local_exists(id: &str) -> bool {
    Config::sessions_dir().join(format!("{id}.json")).exists()
}

/// Delete a locally stored session file. Returns `false` when no such file
/// existed (not an error — `/delete` treats "already gone" as success).
pub fn delete_local(id: &str, _config: &Config) -> AppResult<bool> {
    let path = Config::sessions_dir().join(format!("{id}.json"));
    let _ = std::fs::remove_file(queued_path(id));
    if !path.exists() {
        return Ok(false);
    }
    std::fs::remove_file(&path)?;
    Ok(true)
}

/// Очередь сообщений чата лежит отдельно от сессии: она меняется посреди хода.
fn queued_path(id: &str) -> std::path::PathBuf {
    Config::data_dir().join("queued").join(format!("{id}.json"))
}

/// Записать очередь сессии; пустая очередь удаляет файл.
pub fn write_queued<T: Serialize>(id: &str, items: &[T]) {
    let path = queued_path(id);
    if items.is_empty() {
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("queued-messages remove failed: {error}");
        }
        return;
    }
    let written = serde_json::to_vec(items)
        .map_err(std::io::Error::other)
        .and_then(|json| {
            std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
            crate::util::atomic_write(&path, &json)
        });
    match written {
        // В очереди тот же текст, что в истории: читать её нужно только владельцу.
        Ok(()) => crate::config::restrict_to_owner(&path),
        Err(error) => tracing::warn!("queued-messages write failed: {error}"),
    }
}

/// Очередь, оставшаяся от прошлого запуска; нет файла или он битый — пусто.
pub fn read_queued<T: serde::de::DeserializeOwned>(id: &str) -> Vec<T> {
    let Ok(bytes) = std::fs::read(queued_path(id)) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        tracing::warn!("queued-messages file for {id} is unreadable: {error}");
        Vec::new()
    })
}

pub fn timestamp_now() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub fn save_local(session: &Session, _config: &Config) -> AppResult<()> {
    let dir = Config::sessions_dir();
    std::fs::create_dir_all(&dir)?;

    let path = dir.join(format!("{}.json", session.id));
    let json = serde_json::to_string_pretty(session)?;
    crate::util::atomic_write(&path, json.as_bytes())?;
    Ok(())
}

pub fn derive_title(messages: &[ChatMessage]) -> String {
    for msg in messages.iter().rev() {
        let text = match msg.role {
            crate::provider::Role::User | crate::provider::Role::Assistant => msg.visible_content(),
            _ => continue,
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let first_line = trimmed.lines().next().unwrap_or(trimmed);
            if first_line.chars().count() > 80 {
                let truncated: String = first_line.chars().take(80).collect();
                return format!("{}...", truncated);
            }
            return first_line.to_string();
        }
    }
    "Empty conversation".to_string()
}

pub fn history_path() -> std::path::PathBuf {
    Config::data_dir().join("history.json")
}

pub fn load_history() -> Vec<String> {
    let path = history_path();
    if !path.exists() {
        return Vec::new();
    }
    let mut history: Vec<String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    // Старые записи с ключами (`/providers … <ключ>`) вычищаем из файла.
    let before = history.len();
    history.retain(|entry| !is_sensitive_input(entry));
    if history.len() != before {
        write_history(&history);
    }
    history
}

/// Ввод, которого нет смысла и нельзя хранить в истории: команды, куда вписывают
/// ключ, и всё, что похоже на ключ. История нужна для стрелки вверх, не для архива.
pub fn is_sensitive_input(input: &str) -> bool {
    let trimmed = input.trim_start();
    let Some(command) = trimmed.strip_prefix('/') else {
        return crate::secrets::redact::looks_like_secret(trimmed);
    };
    let mut parts = command.split_whitespace();
    let name = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();
    match name {
        "secrets" => true,
        // `/providers add …` и быстрая форма с ключом последним аргументом.
        // Ключ вписывают только в `/providers add …`; остальные подкоманды историю не пачкают.
        "providers" => {
            rest.first().is_some_and(|word| word.starts_with("add")) && rest.len() > 1
                || rest.iter().any(|t| crate::config::looks_like_key(t))
        }
        // Одна строка добавления сервера несёт `env` и заголовки с токенами.
        "mcp" => rest.first() == Some(&"add") && rest.len() > 1,
        _ => crate::secrets::redact::looks_like_secret(trimmed),
    }
}

/// Append `input` to an in-memory history list with the file's rules:
/// skip a consecutive duplicate, cap at 500 entries. Split from the disk
/// write so the event loop can update its recall list synchronously (the
/// up-arrow must see the new entry immediately) while the file write runs
/// on the persist worker.
pub fn push_history_entry(history: &mut Vec<String>, input: &str) {
    if is_sensitive_input(input) {
        return;
    }
    if history.last().map(|s| s.as_str()) != Some(input) {
        history.push(input.to_string());
    }
    if history.len() > MAX_HISTORY_ENTRIES {
        let excess = history.len() - MAX_HISTORY_ENTRIES;
        history.drain(0..excess);
    }
}

/// Cap on the prompt-recall list (up-arrow history) — was the last inline
/// tunable in this file.
pub const MAX_HISTORY_ENTRIES: usize = 500;

/// Serialize and atomically write the full history list. Blocking — call
/// from the persist worker, not the event loop.
pub fn write_history(history: &[String]) {
    match serde_json::to_string(history) {
        Ok(json) => {
            let path = history_path();
            match crate::util::atomic_write(&path, json.as_bytes()) {
                // В истории бывают куски кода и пути: читать её нужно только владельцу.
                Ok(()) => crate::config::restrict_to_owner(&path),
                Err(error) => tracing::warn!("prompt-history write failed: {error}"),
            }
        }
        Err(error) => tracing::warn!("prompt-history serialize failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `contents` directly to `Config::sessions_dir()/{id}.json`,
    /// bypassing `save_local`, so we can plant a session with an arbitrary
    /// (including wrong) `version` field. `id` should be unique per test to
    /// avoid colliding with other tests or a real user's sessions, since
    /// `Config::sessions_dir()` is a fixed, non-injectable path.
    fn plant_session_file(id: &str, contents: &str) -> std::path::PathBuf {
        let dir = Config::sessions_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.json"));
        std::fs::write(&path, contents).unwrap();
        path
    }

    fn cleanup(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn load_local_rejects_future_session_version() {
        let id = "pooprusteek_test_session_future_version";
        let future_version = SESSION_VERSION + 1;
        let json = format!(
            r#"{{"version":{future_version},"id":"{id}","created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z","workspace_root":"/tmp","model_type":"deepseek-chat","messages":[]}}"#
        );
        let path = plant_session_file(id, &json);

        let config = Config::default();
        let result = load_local(id, &config);

        cleanup(&path);

        let err = result.expect_err("session with a newer version must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains(&future_version.to_string()),
            "error should mention the file's version: {msg}"
        );
        assert!(
            msg.contains(&SESSION_VERSION.to_string()),
            "error should mention the expected version: {msg}"
        );
    }

    /// Очередь переживает перезапуск, а пустая стирает файл.
    #[test]
    fn a_written_queue_reads_back_and_an_empty_one_removes_the_file() {
        let id = "pooprusteek_test_queued_round_trip";
        write_queued(id, &["one".to_string(), "two".to_string()]);
        assert_eq!(read_queued::<String>(id), ["one", "two"]);
        write_queued::<String>(id, &[]);
        assert!(!queued_path(id).exists());
        assert!(read_queued::<String>(id).is_empty());
    }

    #[test]
    fn load_local_accepts_current_session_version() {
        let id = "pooprusteek_test_session_current_version";
        let json = format!(
            r#"{{"version":{SESSION_VERSION},"id":"{id}","created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z","workspace_root":"/tmp","model_type":"deepseek-chat","messages":[]}}"#
        );
        let path = plant_session_file(id, &json);

        let config = Config::default();
        let result = load_local(id, &config);

        cleanup(&path);

        let session = result.expect("session at the current version must load");
        assert_eq!(session.version, SESSION_VERSION);
        assert_eq!(session.id, id);
        // The JSON above predates provider_session_id/broken — `#[serde(default)]`
        // must fill them in rather than fail to parse, or every session file
        // written before this feature would become unloadable.
        assert_eq!(session.provider_session_id, None);
        assert_eq!(session.provider_parent_message_id, None);
        assert!(!session.broken);
    }

    #[test]
    fn save_session_round_trips_provider_identity_and_broken_flag() {
        let id = "pooprusteek_test_session_meta_roundtrip";
        let config = Config::default();
        let meta = SessionMeta {
            tag: Some("Imported".to_string()),
            broken: true,
            remote: RemoteLink::Established {
                session_id: "remote-123".to_string(),
                parent_message_id: Some(9),
            },
            route: None,
            title: None,
        };

        save_session(id, "2020-01-01T00:00:00Z", &[], &config, "/tmp", &meta)
            .expect("save_session should succeed");
        let path = Config::sessions_dir().join(format!("{id}.json"));

        let loaded = load_local(id, &config);
        cleanup(&path);

        let session = loaded.expect("just-saved session must load back");
        assert_eq!(session.tag.as_deref(), Some("Imported"));
        assert!(session.broken);
        assert_eq!(session.provider_session_id.as_deref(), Some("remote-123"));
        assert_eq!(session.provider_parent_message_id, Some(9));
    }

    /// Старый файл без `route_state` грузится; известная цель шлюза не затирается
    /// сохранением, которое её не знает (как `stored_link`).
    #[test]
    fn route_state_loads_from_old_files_and_survives_an_unaware_save() {
        use crate::gateway::state::RouteState;
        let id = "pooprusteek_test_session_route_state";
        let config = Config::default();
        let route = RouteState {
            route: None,
            account: crate::gateway::types::AccountId::parse("claude-work").unwrap(),
            model: "opus".to_string(),
        };
        let known = SessionMeta {
            route: Some(route.clone()),
            ..SessionMeta::default()
        };
        save_session(id, "2020-01-01T00:00:00Z", &[], &config, "/tmp", &known).unwrap();
        // Сохранение, не знающее цели (провайдер без шлюза), её не стирает.
        save_session(
            id,
            "2020-01-01T00:00:00Z",
            &[],
            &config,
            "/tmp",
            &SessionMeta::default(),
        )
        .unwrap();
        let path = Config::sessions_dir().join(format!("{id}.json"));
        let loaded = load_local(id, &config);
        cleanup(&path);
        assert_eq!(loaded.unwrap().route_state, Some(route));

        let old = r#"{"version":1,"id":"x","created_at":"a","updated_at":"b","workspace_root":"/","model_type":"m","messages":[]}"#;
        let session: Session = serde_json::from_str(old).unwrap();
        assert!(session.route_state.is_none());
        let json = serde_json::to_string(&session).unwrap();
        assert!(
            !json.contains("route_state"),
            "an absent state is not written: {json}"
        );
    }

    /// Старый файл без заголовка грузится, а сохранение, которое заголовка не
    /// знает, не стирает уже придуманный (как `route_state`).
    #[test]
    fn a_title_loads_from_old_files_and_survives_an_unaware_save() {
        let id = "pooprusteek_test_session_title";
        let config = Config::default();
        let known = SessionMeta {
            title: Some("Сборка проекта".to_string()),
            ..SessionMeta::default()
        };
        save_session(id, "2020-01-01T00:00:00Z", &[], &config, "/tmp", &known).unwrap();
        // Автосейв следующего хода о заголовке не знает.
        save_session(
            id,
            "2020-01-01T00:00:00Z",
            &[ChatMessage::user("ещё вопрос")],
            &config,
            "/tmp",
            &SessionMeta::default(),
        )
        .unwrap();
        let path = Config::sessions_dir().join(format!("{id}.json"));
        let loaded = load_local(id, &config);
        cleanup(&path);
        assert_eq!(loaded.unwrap().title.as_deref(), Some("Сборка проекта"));

        // Файл, написанный до появления поля.
        let old = r#"{"version":1,"id":"x","created_at":"a","updated_at":"b","workspace_root":"/","model_type":"m","messages":[]}"#;
        let session: Session = serde_json::from_str(old).unwrap();
        assert!(session.title.is_none());
        let json = serde_json::to_string(&session).unwrap();
        assert!(
            !json.contains("\"title\""),
            "an absent title is not written: {json}"
        );
    }

    /// В списке сессий служебный заголовок важнее запасного из первой реплики.
    #[test]
    fn the_session_list_prefers_the_service_title_over_the_fallback() {
        let config = Config::default();
        let titled = "pooprusteek_test_session_list_title";
        let fallback = "pooprusteek_test_session_list_fallback";
        let meta = |title: Option<&str>| SessionMeta {
            title: title.map(str::to_string),
            ..SessionMeta::default()
        };
        save_session(
            titled,
            "2020-01-01T00:00:00Z",
            &[ChatMessage::user("как собрать проект?")],
            &config,
            "/tmp",
            &meta(Some("Сборка проекта")),
        )
        .unwrap();
        save_session(
            fallback,
            "2020-01-01T00:00:00Z",
            &[ChatMessage::user("как собрать проект?")],
            &config,
            "/tmp",
            &meta(None),
        )
        .unwrap();

        let listed = list_sessions().expect("the list reads");
        let by_id = |id: &str| {
            listed
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.title.clone())
                .expect("the session is listed")
        };
        let titled_row = by_id(titled);
        let fallback_row = by_id(fallback);
        for id in [titled, fallback] {
            cleanup(&Config::sessions_dir().join(format!("{id}.json")));
        }
        assert_eq!(titled_row, "Сборка проекта");
        assert_eq!(
            fallback_row, "как собрать проект?",
            "no service title leaves the heuristic in charge"
        );
    }

    #[test]
    fn list_sessions_skips_unparseable_files_without_erroring() {
        let id = "pooprusteek_test_session_corrupt";
        let path = plant_session_file(id, "{ this is not valid json");

        let _config = Config::default();
        let result = list_sessions();

        cleanup(&path);

        // A single corrupt file must not fail the whole listing — it should
        // be skipped (and, per session.rs, warned about via tracing).
        assert!(
            result.is_ok(),
            "list_sessions should not error on a corrupt file: {result:?}"
        );
    }

    /// Дефект, стоивший здоровой сессии связи с серверным тредом: прогон с
    /// испорченным токеном не заводит серверной сессии, `session_identity()`
    /// отдаёт `None`, и это «не знаю» записывалось как «связи нет».
    #[test]
    fn an_unknown_link_does_not_erase_the_stored_one() {
        let id = "pooprusteek_test_session_unknown_link_preserves";
        let config = Config::default();
        let path = Config::sessions_dir().join(format!("{id}.json"));
        let _ = std::fs::remove_file(&path);

        save_session(
            id,
            "2020-01-01T00:00:00Z",
            &[],
            &config,
            "/tmp",
            &SessionMeta {
                remote: RemoteLink::Established {
                    session_id: "remote-123".to_string(),
                    parent_message_id: Some(9),
                },
                ..SessionMeta::default()
            },
        )
        .expect("the first save must succeed");

        // Второй прогон ничего про связь не узнал.
        save_session(
            id,
            "2020-01-01T00:00:00Z",
            &[ChatMessage::user("a later turn")],
            &config,
            "/tmp",
            &SessionMeta::default(),
        )
        .expect("the second save must succeed");

        let loaded = load_local(id, &config);
        let _ = std::fs::remove_file(&path);

        let session = loaded.expect("the session must load back");
        assert_eq!(
            session.provider_session_id.as_deref(),
            Some("remote-123"),
            "an unknown link must leave the stored one alone"
        );
        assert_eq!(session.provider_parent_message_id, Some(9));
        assert_eq!(session.messages.len(), 1, "the turn itself must be saved");
    }

    /// Обратная сторона: прогон, который завёл свою серверную сессию,
    /// обязан перезаписать прежнюю — иначе цепочка ходов уедет в чужой тред.
    #[test]
    fn an_established_link_replaces_the_stored_one() {
        let id = "pooprusteek_test_session_established_link_wins";
        let config = Config::default();
        let path = Config::sessions_dir().join(format!("{id}.json"));
        let _ = std::fs::remove_file(&path);

        for (session_id, parent) in [("first-remote", Some(1)), ("second-remote", Some(2))] {
            save_session(
                id,
                "2020-01-01T00:00:00Z",
                &[],
                &config,
                "/tmp",
                &SessionMeta {
                    remote: RemoteLink::Established {
                        session_id: session_id.to_string(),
                        parent_message_id: parent,
                    },
                    ..SessionMeta::default()
                },
            )
            .expect("save must succeed");
        }

        let loaded = load_local(id, &config);
        let _ = std::fs::remove_file(&path);

        let session = loaded.expect("the session must load back");
        assert_eq!(
            session.provider_session_id.as_deref(),
            Some("second-remote")
        );
        assert_eq!(session.provider_parent_message_id, Some(2));
    }

    /// Первого файла нет — переносить нечего, и это не ошибка.
    #[test]
    fn an_unknown_link_on_a_first_save_is_simply_absent() {
        let id = "pooprusteek_test_session_unknown_link_first_save";
        let config = Config::default();
        let path = Config::sessions_dir().join(format!("{id}.json"));
        let _ = std::fs::remove_file(&path);

        save_session(
            id,
            "2020-01-01T00:00:00Z",
            &[],
            &config,
            "/tmp",
            &SessionMeta::default(),
        )
        .expect("the first save must succeed");

        let loaded = load_local(id, &config);
        let _ = std::fs::remove_file(&path);

        let session = loaded.expect("the session must load back");
        assert_eq!(session.provider_session_id, None);
        assert_eq!(session.provider_parent_message_id, None);
    }
}

#[cfg(test)]
mod history_privacy_tests {
    use super::*;

    #[test]
    fn commands_that_carry_a_key_are_sensitive() {
        for input in [
            "/providers add lm http://localhost:1234/v1 qwen sk-secret-key-0000",
            "/providers add lm http://x/v1",
            "/providers lm openai http://x/v1 m abcdefghijklmnopqrstuvwxyz0123456789ABCD",
            "/secrets set global/x value",
            "/secrets list",
            "/mcp add {\"command\":\"x\",\"env\":{\"K\":\"v\"}}",
            "use sk-proj-abcdefghijklmnopqrstuvwxyz please",
        ] {
            assert!(is_sensitive_input(input), "{input}");
        }
    }

    #[test]
    fn ordinary_input_is_kept() {
        for input in [
            "/providers",
            "/providers tools lmstudio native",
            "/providers lm http://localhost:1234/v1 qwen mykey",
            "/models qwen",
            "/mcp reload",
            "fix the failing test",
            "/rate 500",
        ] {
            assert!(!is_sensitive_input(input), "{input}");
        }
    }

    #[test]
    fn a_sensitive_line_never_enters_the_recall_list() {
        let mut history = vec!["hello".to_string()];
        push_history_entry(
            &mut history,
            "/providers add a http://x/v1 m sk-key-aaaaaaaaaaaaaaaa",
        );
        push_history_entry(&mut history, "world");
        assert_eq!(history, ["hello", "world"]);
    }
}
