use std::collections::HashSet;
use std::io::{self, Read};
use std::path::PathBuf;

use anyhow::{Result, ensure};
use chrono::DateTime;
use clap::{CommandFactory, Parser};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, Row, params};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "recall",
    about = "Find original prompts in one local workspace. Read keywords from stdin."
)]
struct Recall {
    #[arg(long)]
    workspace: PathBuf,
    #[arg(long, env = "CASS_DB_PATH")]
    db: Option<PathBuf>,
    #[arg(long, help = "Include delegated and synthetic prompts")]
    all: bool,
    #[arg(long, help = "Read one result by ID")]
    read: Option<String>,
    #[arg(
        long,
        requires = "read",
        help = "Read the last assistant reply in this turn"
    )]
    reply: bool,
}

pub fn command() -> clap::Command {
    Recall::command()
}

fn metadata(row: &Row<'_>, column: usize) -> Result<Value> {
    if let Some(bytes) = row.get_ref(column)?.as_blob_or_null()? {
        return Ok(rmp_serde::from_slice(bytes)?);
    }
    Ok(match row.get_ref(column + 1)?.as_str_or_null()? {
        Some(text) if !text.is_empty() => serde_json::from_str(text)?,
        _ => Value::Null,
    })
}

fn query(input: &str) -> Result<String> {
    let mut terms = Vec::new();
    for term in input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
    {
        let word = format!("\"{}\"", term.to_lowercase());
        if !terms.contains(&word) {
            terms.push(word);
        }
    }
    ensure!((1..=12).contains(&terms.len()), "Use 1–12 keywords");
    if terms.len() == 1 {
        return Ok(terms.remove(0));
    }
    let mut pairs = Vec::new();
    for (i, word) in terms.iter().enumerate() {
        for other in &terms[i + 1..] {
            pairs.push(format!("{word} AND {other}"));
        }
    }
    Ok(pairs.join(" OR "))
}

fn excerpt(text: &str) -> Result<String> {
    let sensitive = Regex::new(
        r"(?i)password|credential|api[_ -]?key|bearer|secret|token|private key|authorization|cookie|gh[pousr]_|sk-|AKIA|passphrase|pwd\s*[:=]|://[^\s/]+@|[\w-]{32,}",
    )?;
    Ok(if sensitive.is_match(text) {
        "[withheld]".into()
    } else {
        text.chars().take(480).collect()
    })
}

fn search(args: &Recall, input: &str) -> Result<Value> {
    ensure!(
        args.workspace.is_absolute() && args.workspace.parent().is_some(),
        "Use an absolute workspace path"
    );
    let workspace = args
        .workspace
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid workspace"))?;
    let expr = query(input)?;
    let path = args
        .db
        .clone()
        .unwrap_or_else(coding_agent_search::default_db_path);
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch(
        "PRAGMA temp_store=MEMORY; BEGIN;
        CREATE VIRTUAL TABLE temp.prompts USING fts5(body, tokenize='porter unicode61');",
    )?;
    let mut candidates = db.prepare(
        "SELECT m.id,m.content,a.slug,c.metadata_bin,c.metadata_json,m.extra_bin,m.extra_json,c.source_path
         FROM workspaces w JOIN conversations c ON c.workspace_id=w.id
         JOIN agents a ON a.id=c.agent_id CROSS JOIN messages m ON m.conversation_id=c.id
         WHERE w.path=?1 AND c.source_id='local' AND m.role='user' AND m.content!='[REDACTED]'")?;
    let mut rows = candidates.query([workspace])?;
    let mut insert = db.prepare("INSERT INTO temp.prompts(rowid,body) VALUES (?,?)")?;
    while let Some(row) = rows.next()? {
        let text: String = row.get(1)?;
        if !args.all {
            let agent: String = row.get(2)?;
            let path: String = row.get(7)?;
            if path.contains("/subagents/")
                || ["<", "# AGENTS.md", "[Tool", "[System"]
                    .iter()
                    .any(|prefix| text.trim_start().starts_with(*prefix))
            {
                continue;
            }
            if matches!(agent.as_str(), "codex" | "opencode") {
                let meta = metadata(row, 3)?;
                if meta["is_subagent"] == true || meta["parent_id"].is_string() {
                    continue;
                }
                if agent == "opencode"
                    && (meta["is_subagent"] != false || metadata(row, 5)?["type"] != "user")
                {
                    continue;
                }
            }
        }
        insert.execute(params![row.get::<_, i64>(0)?, text])?;
    }
    let mut ranked = db.prepare(
        "SELECT a.slug, c.external_id, m.idx, m.created_at, m.content, c.id
         FROM temp.prompts p JOIN messages m ON m.id=p.rowid
         JOIN conversations c ON c.id=m.conversation_id JOIN agents a ON a.id=c.agent_id
         WHERE prompts MATCH ?1 ORDER BY p.rank,m.created_at DESC,m.id DESC",
    )?;
    let mut matches = ranked.query([expr])?;
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let valid = Regex::new(r"(?i)(?:^ses_[a-z0-9]+|[a-f0-9-]{36})$")?;
    while let Some(row) = matches.next()? {
        let source: String = row.get(0)?;
        let external: Option<String> = row.get(1)?;
        let index: i64 = row.get(2)?;
        let created: Option<i64> = row.get(3)?;
        let text: String = row.get(4)?;
        let conversation: i64 = row.get(5)?;
        let stem = external
            .as_deref()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .trim_end_matches(".zst")
            .trim_end_matches(".jsonl");
        let session = valid.find(stem).map(|m| m.as_str());
        let key = serde_json::to_vec(&(workspace, &source, conversation, index, &text))?;
        let id = blake3::hash(&key).to_hex()[..16].to_owned();
        if !seen.insert(id.clone()) {
            continue;
        }
        if seen.len() > 5 {
            break;
        }
        if args.read.as_ref().is_some_and(|selected| selected != &id) {
            continue;
        }
        let date = created
            .and_then(DateTime::from_timestamp_millis)
            .map(|d| d.to_rfc3339());
        let mut hit =
            json!({"id":id, "session":session, "source":source, "index":index,"date":date});
        if args.read.is_some() {
            let content = if args.reply {
                db.query_row("SELECT content FROM messages WHERE conversation_id=?1 AND idx>?2 AND role='agent'
                  AND idx<COALESCE((SELECT MIN(idx) FROM messages WHERE conversation_id=?1 AND idx>?2 AND role='user'),9223372036854775807)
                  ORDER BY idx DESC LIMIT 1",params![conversation,index],|r| r.get::<_,String>(0))?
            } else {
                text
            };
            hit["excerpt"] = Value::String(excerpt(&content)?);
        }
        results.push(hit);
    }
    ensure!(
        args.read.is_none() || !results.is_empty(),
        "Result unavailable"
    );
    Ok(json!({"results":results}))
}

pub fn run() -> Result<()> {
    let args = Recall::parse_from(std::env::args_os().skip(1));
    let mut input = String::new();
    io::stdin().take(4097).read_to_string(&mut input)?;
    ensure!(input.len() <= 4096, "Query too long");
    println!("{}", search(&args, &input)?);
    Ok(())
}
