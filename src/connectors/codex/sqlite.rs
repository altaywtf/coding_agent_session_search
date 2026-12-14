use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use franken_agent_detection::{
    DiscoveredSourceRole, LOCAL_SOURCE_ID, SourceCompletion, SourceKind, SourceScanHooks,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::path_policy::ScanExclusions;
use super::{
    DetectionResult, DiscoveredSourceFile, NormalizedConversation, NormalizedMessage, ScanContext,
    ScanRoot, archives, reindex_messages,
};

#[derive(Default)]
pub(super) struct History {
    sources: Vec<Store>,
    state: Option<DiscoveredSourceFile>,
    threads: HashMap<String, Thread>,
    seen: HashSet<String>,
    rollouts: HashMap<PathBuf, String>,
    exclusions: Option<ScanExclusions>,
}

struct Store {
    primary: DiscoveredSourceFile,
    sidecars: Vec<DiscoveredSourceFile>,
    recovered: bool,
}

#[derive(Default)]
struct Thread {
    workspace: Option<PathBuf>,
    child: bool,
    partial: Option<bool>,
    rollout: Option<PathBuf>,
}

fn enabled() -> bool {
    std::env::var("CASS_CODEX_SQLITE").as_deref() == Ok("1")
}

fn recovery_dir() -> Option<PathBuf> {
    std::env::var_os("CASS_CODEX_RECOVERY_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(super) fn detect(result: &mut DetectionResult) {
    if !enabled() {
        return;
    }
    let home = archives::default_home(&ScanContext::local_default(PathBuf::new(), None));
    if (home.join("thread_history_1.sqlite").is_file() && home.join("state_5.sqlite").is_file())
        || recovery_dir().is_some_and(|path| path.is_dir())
    {
        result.detected = true;
        result.evidence.push("Codex SQLite history".into());
        let sessions = home.join("sessions");
        result.root_paths.retain(|path| path != &sessions);
        if !result.root_paths.contains(&home) {
            result.root_paths.push(home);
        }
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn database(
    path: PathBuf,
    role: DiscoveredSourceRole,
    exclusions: &ScanExclusions,
) -> Result<Option<DiscoveredSourceFile>> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let file = sidecar(&path, suffix);
        if exclusions.try_excludes_codex(&file)? || file.is_symlink() {
            return Ok(None);
        }
    }
    if !path.try_exists()? || !path.is_file() {
        return Ok(None);
    }
    let parent = path.parent().context("missing database parent")?;
    let root = ScanRoot::local(parent.to_owned());
    Ok(Some(
        DiscoveredSourceFile::new("codex", &root, path, role, true).with_fs_metadata(),
    ))
}

impl History {
    pub(super) fn discover(ctx: &ScanContext) -> Result<Self> {
        let mut history = Self::default();
        if !enabled() {
            return Ok(history);
        }
        let home = archives::default_home(ctx);
        if !ctx.use_default_detection()
            && !matches!(ctx.scan_roots.as_slice(), [root]
                if root.path == home && root.origin.kind == SourceKind::Local
                    && root.origin.source_id == LOCAL_SOURCE_ID)
        {
            return Ok(history);
        }
        let exclusions = ScanExclusions::from_env();
        if exclusions.try_excludes_codex(&home)? {
            return Ok(history);
        }
        history.state = database(
            home.join("state_5.sqlite"),
            DiscoveredSourceRole::MetadataSidecar,
            &exclusions,
        )?;
        if history.state.is_some() {
            history.add(home.join("thread_history_1.sqlite"), false, &exclusions)?;
        }
        if let Some(dir) = recovery_dir()
            && !exclusions.try_excludes_codex(&dir)?
            && dir.try_exists()?
        {
            let mut paths = Vec::new();
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("recovered-")
                    && entry.file_type()?.is_dir()
                    && !exclusions.try_excludes_codex(&entry.path())?
                {
                    paths.push(entry.path().join("history.sqlite"));
                }
            }
            paths.sort_unstable();
            for path in paths.into_iter().rev() {
                history.add(path, true, &exclusions)?;
            }
        }
        for (path, resolved) in exclusions.reuse_identity()? {
            for excluded in [&path, &resolved] {
                if let Some(id) = rollout_id(excluded) {
                    history.seen.insert(id.to_owned());
                }
            }
        }
        history.exclusions = Some(exclusions);
        Ok(history)
    }

    fn add(&mut self, path: PathBuf, recovered: bool, exclusions: &ScanExclusions) -> Result<()> {
        let Some(primary) = database(path, DiscoveredSourceRole::SqliteDatabase, exclusions)?
        else {
            return Ok(());
        };
        let mut sidecars: Vec<_> = self.state.iter().cloned().collect();
        for source in std::iter::once(&primary).chain(&self.state) {
            let wal = sidecar(&source.source_path, "-wal");
            if wal.is_file() {
                sidecars.push(
                    DiscoveredSourceFile::new(
                        "codex",
                        &ScanRoot::local(source.scan_root.clone()),
                        wal,
                        DiscoveredSourceRole::MetadataSidecar,
                        true,
                    )
                    .with_fs_metadata(),
                );
            }
        }
        self.sources.push(Store {
            primary,
            sidecars,
            recovered,
        });
        Ok(())
    }

    pub(super) fn append_sources(self, files: &mut Vec<DiscoveredSourceFile>) {
        let mut paths = HashSet::new();
        for store in self.sources {
            for source in std::iter::once(store.primary).chain(store.sidecars) {
                if paths.insert(source.source_path.clone()) {
                    files.push(source);
                }
            }
        }
    }

    pub(super) fn prepare(&mut self, ctx: &ScanContext) -> Result<()> {
        if let Some(state) = &self.state {
            self.threads = threads(&open(&state.source_path)?, false)?;
        }
        if !self.sources.is_empty() && ctx.since_ts.is_some() {
            let mut full = ctx.clone();
            full.since_ts = None;
            for source in archives::discover(&full)? {
                self.observe(&source);
            }
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, source: &DiscoveredSourceFile) {
        if !self.sources.is_empty()
            && let Some(id) = rollout_id(&source.source_path)
        {
            self.rollouts
                .insert(source.source_path.clone(), id.to_owned());
        }
    }

    pub(super) fn admit(&mut self, source: &DiscoveredSourceFile) {
        self.rollouts.remove(&source.source_path);
    }

    pub(super) fn annotate(&self, conversation: &mut NormalizedConversation) {
        if let Some(id) = rollout_id(&conversation.source_path)
            && let Some(thread) = self.threads.get(id)
            && let Some(metadata) = conversation.metadata.as_object_mut()
        {
            metadata.insert("is_subagent".into(), Value::Bool(thread.child));
            metadata.insert("thread_id".into(), Value::String(id.into()));
        }
    }

    pub(super) fn scan(
        self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let Some(exclusions) = self.exclusions else {
            return Ok(());
        };
        let mut seen = self.seen;
        seen.extend(self.rollouts.into_values());
        for store in self.sources {
            if !hooks.should_scan(&store.primary) {
                continue;
            }
            let path = &store.primary.source_path;
            let db = open(path)?;
            let recovered = if store.recovered {
                threads(&db, true)?
            } else {
                HashMap::new()
            };
            let sql = if store.recovered {
                "SELECT thread_id, ordinal, created_at_ms, kind, item_json FROM items
                 WHERE kind IN ('userMessage','agentMessage','assistantMessage')
                 ORDER BY thread_id, ordinal"
            } else {
                "SELECT thread_id, rollout_ordinal, created_at_ms, item_type, item_json FROM thread_items
                 WHERE item_type IN ('userMessage','agentMessage','assistantMessage')
                 ORDER BY thread_id, rollout_ordinal"
            };
            let mut statement = db.prepare(sql)?;
            let mut rows = statement.query([])?;
            let mut current: Option<NormalizedConversation> = None;
            let mut emitted = 0;
            let mut finish = |conversation: Option<NormalizedConversation>,
                              seen: &mut HashSet<String>|
             -> Result<()> {
                if let Some(mut conversation) = conversation
                    && !conversation.messages.is_empty()
                {
                    reindex_messages(&mut conversation.messages);
                    if let Some(id) = &conversation.external_id {
                        seen.insert(id.clone());
                    }
                    emit(conversation)?;
                    emitted += 1;
                }
                Ok(())
            };
            let mut previous = String::new();
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                if id != previous {
                    finish(current.take(), &mut seen)?;
                    previous.clone_from(&id);
                    if let Some(tick) = &ctx.progress_tick {
                        tick();
                    }
                    let active = self.threads.get(&id);
                    let thread = if store.recovered {
                        recovered.get(&id)
                    } else {
                        active
                    };
                    let Some(thread) = thread else { continue };
                    if seen.contains(&id)
                        || Path::new(&id).file_name() != Some(std::ffi::OsStr::new(&id))
                        || exclusions.try_excludes_codex(&path.join(&id))?
                        || active
                            .and_then(|t| t.rollout.as_ref())
                            .is_some_and(|p| exclusions.try_excludes_codex(p).unwrap_or(true))
                    {
                        continue;
                    }
                    current = Some(NormalizedConversation {
                        agent_slug: "codex".into(),
                        external_id: Some(id.clone()),
                        title: None,
                        workspace: thread
                            .workspace
                            .clone()
                            .or_else(|| active?.workspace.clone()),
                        source_path: path.clone(),
                        started_at: None,
                        ended_at: None,
                        metadata: json!({
                            "source": if store.recovered { "codex_recovered" } else { "codex_sqlite" },
                            "thread_id": id,
                            "is_subagent": thread.child || active.is_some_and(|t| t.child),
                            "partial": thread.partial.unwrap_or(true),
                        }),
                        messages: Vec::new(),
                    });
                }
                let Some(conversation) = &mut current else {
                    continue;
                };
                let user = row.get_ref(3)?.as_str()? == "userMessage";
                let Ok(item) = serde_json::from_slice::<Value>(row.get_ref(4)?.as_bytes()?) else {
                    conversation.metadata["partial"] = Value::Bool(true);
                    continue;
                };
                let content = text(&item, user);
                if content.trim().is_empty() {
                    continue;
                }
                let created_at: Option<i64> = row.get(2)?;
                conversation.started_at = conversation.started_at.or(created_at);
                conversation.ended_at = created_at.or(conversation.ended_at);
                conversation.messages.push(NormalizedMessage {
                    idx: 0,
                    role: if user { "user" } else { "assistant" }.into(),
                    author: None,
                    created_at,
                    content,
                    extra: json!({"ordinal": row.get::<_, i64>(1)?}),
                    invocations: Vec::new(),
                    snippets: Vec::new(),
                });
            }
            finish(current, &mut seen)?;
            hooks.complete(&SourceCompletion {
                source: store.primary,
                required_sidecars: store.sidecars,
                conversations_emitted: emitted,
            })?;
        }
        Ok(())
    }
}

fn open(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| anyhow::anyhow!("cannot open Codex history database"))?;
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA query_only=ON; PRAGMA temp_store=MEMORY; BEGIN",
    )?;
    Ok(db)
}

fn threads(db: &Connection, recovered: bool) -> Result<HashMap<String, Thread>> {
    let mut statement = db.prepare("SELECT * FROM threads")?;
    let workspace = statement.column_index(if recovered { "workspace" } else { "cwd" })?;
    let source = statement.column_index("source").ok();
    let partial = statement
        .column_index("partial")
        .or_else(|_| statement.column_index("is_partial"))
        .ok();
    let rollout = statement.column_index("rollout_path").ok();
    let child_column = statement.column_index("is_subagent").ok();
    let mut rows = statement.query([])?;
    let mut result = HashMap::new();
    while let Some(row) = rows.next()? {
        let source = source.and_then(|i| row.get::<_, String>(i).ok());
        let child = child_column.is_some_and(|i| row.get::<_, bool>(i).unwrap_or(false))
            || source.is_some_and(|s| {
                s.eq_ignore_ascii_case("subagent")
                    || serde_json::from_str::<Value>(&s)
                        .is_ok_and(|value| value.get("subagent").is_some())
            });
        result.insert(
            row.get("id")?,
            Thread {
                workspace: row.get::<_, Option<String>>(workspace)?.map(PathBuf::from),
                child,
                partial: partial.and_then(|i| row.get(i).ok()),
                rollout: rollout
                    .and_then(|i| row.get::<_, String>(i).ok())
                    .map(PathBuf::from),
            },
        );
    }
    Ok(result)
}

fn rollout_id(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?.strip_prefix("rollout-")?;
    let stem = name.strip_suffix(".zst").unwrap_or(name);
    let stem = stem
        .strip_suffix(".jsonl")
        .or_else(|| stem.strip_suffix(".json"))?;
    Some(
        if stem.as_bytes().get(10) == Some(&b'T') && stem.as_bytes().get(19) == Some(&b'-') {
            &stem[20..]
        } else {
            stem
        },
    )
}

fn text(item: &Value, user: bool) -> String {
    if !user && let Some(text) = item.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
