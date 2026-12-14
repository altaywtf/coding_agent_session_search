use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rusqlite::Connection;
use serde_json::Value;

fn cass(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cass"));
    cmd.env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("CODEX_HOME", root.join(".codex"))
        .env("CASS_DATA_DIR", root.join("archive"))
        .env("CASS_CODEX_SQLITE", "1")
        .env("XDG_DATA_HOME", root.join(".local/share"))
        .env("RUST_LOG", "error");
    cmd
}

fn recall(root: &Path, input: &str, args: &[&str]) -> Value {
    let mut child = cass(root)
        .args(["recall", "--workspace", "/demo"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    serde_json::from_slice::<Value>(&result.stdout).unwrap()["results"].take()
}

fn seed_opencode(home: &Path) -> anyhow::Result<std::path::PathBuf> {
    let oc = home.join(".local/share/opencode");
    fs::create_dir_all(&oc)?;
    Connection::open(oc.join("opencode.db"))?.execute_batch(r#"
        CREATE TABLE session_v2(id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT,
          slug TEXT, directory TEXT, title TEXT, version TEXT, time_created INTEGER, time_updated INTEGER);
        CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
          seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
        INSERT INTO session_v2 VALUES
          ('ses_root','project',NULL,'root','/demo','Root','2.4.4',1700000000000,1700000001000),
          ('ses_child','project','ses_root','child','/demo','Child','2.4.4',1700000000000,1700000001000),
          ('ses_other','project',NULL,'other','/demo/other','Other','2.4.4',1700000000000,1700000001000);
        INSERT INTO session_message VALUES
          ('msg_a','ses_root','user',1,1700000000000,1700000000000,'{"text":"maple planting"}'),
          ('msg_b','ses_root','synthetic',2,1700000000100,1700000000100,'{"text":"maple context"}'),
          ('msg_c','ses_child','user',1,1700000000200,1700000000200,'{"text":"maple delegation"}'),
          ('msg_d','ses_other','user',1,1700000000300,1700000000300,'{"text":"maple elsewhere"}');
    "#)?;
    Ok(oc.join("opencode.db"))
}

#[test]
fn locked_claude_file_does_not_block_opencode_replay() -> anyhow::Result<()> {
    let scratch = tempfile::tempdir()?;
    let home = scratch.path().canonicalize()?;
    let store = seed_opencode(&home)?;
    assert!(cass(&home).args(["index", "--full"]).status()?.success());
    let archive = home.join("archive/agent_search.db");
    let debt = serde_json::json!({"connector":"oc","source_id":"local","path":store}).to_string();
    let key = format!("watch_lexical_replay_v1:{}", blake3::hash(debt.as_bytes()));
    let watermark = || -> rusqlite::Result<String> {
        Connection::open(&archive)?.query_row(
            "SELECT value FROM meta WHERE key='last_scan_ts'",
            [],
            |r| r.get(0),
        )
    };
    let before = watermark()?;
    Connection::open(&archive)?
        .execute("INSERT INTO meta(key,value) VALUES (?,?)", (&key, debt))?;
    let project = home.join(".claude/projects/-demo");
    fs::create_dir_all(&project)?;
    let mut file = fs::File::create(project.join("019b76da-a800-7000-8000-000000000001.jsonl"))?;
    writeln!(
        file,
        "{}",
        serde_json::json!({"type":"user","message":{"role":"user","content":"walnut"},"cwd":"/demo","sessionId":"019b76da-a800-7000-8000-000000000001"})
    )?;
    file.try_lock()?;
    let output = cass(&home)
        .args(["index", "--full", "--json", "--no-progress-events"])
        .output()?;
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["indexing_stats"]["deferred_active_sources"], 1);
    assert_eq!(watermark()?, before);
    let pending: bool = Connection::open(&archive)?.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE key=?)",
        [&key],
        |r| r.get(0),
    )?;
    assert!(!pending);
    drop(file);
    assert!(cass(&home).args(["index", "--full"]).status()?.success());
    assert_eq!(
        recall(&home, "walnut", &["--all"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
    Ok(())
}

#[test]
fn retain_delegation_but_find_original_prompts_and_bounded_replies() -> anyhow::Result<()> {
    let scratch = tempfile::tempdir()?;
    let home = scratch.path();
    let store = seed_opencode(home)?;
    let codex = home.join(".codex");
    fs::create_dir_all(codex.join("sessions"))?;
    Connection::open(codex.join("state_5.sqlite"))?.execute_batch(
        r#"
        CREATE TABLE threads(id TEXT PRIMARY KEY, cwd TEXT, source TEXT, rollout_path TEXT);
        INSERT INTO threads VALUES ('019b76da-a800-7000-8000-000000000001','/demo','cli','');
        INSERT INTO threads VALUES ('019b76da-a800-7000-8000-000000000002','/demo','cli','');
    "#,
    )?;
    Connection::open(codex.join("thread_history_1.sqlite"))?.execute_batch(r#"
        CREATE TABLE thread_items(thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER,
          created_at_ms INTEGER, item_type TEXT, item_json TEXT);
        INSERT INTO thread_items VALUES
          ('019b76da-a800-7000-8000-000000000002','a','1',1,1767225600000,'userMessage','{"type":"userMessage","content":[{"type":"text","text":"missing spruce review"}]}'),
          ('019b76da-a800-7000-8000-000000000001','a','1',1,1767225600000,'userMessage','{"type":"userMessage","id":"1","content":[{"type":"text","text":"archiving cedar deployments"}]}'),
          ('019b76da-a800-7000-8000-000000000001','a','2',2,1767225600100,'agentMessage','{"type":"agentMessage","id":"2","text":"Finished."}'),
          ('019b76da-a800-7000-8000-000000000001','b','3',3,1767225600200,'userMessage','{"type":"userMessage","id":"3","content":[{"type":"text","text":"password policy migration"}]}'),
          ('019b76da-a800-7000-8000-000000000001','b','4',4,1767225600300,'agentMessage','{"type":"agentMessage","id":"4","text":"Later."}');
    "#)?;
    let sessions = codex.join("sessions/2026/01/01");
    fs::create_dir_all(&sessions)?;
    let metadata = br#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"019b76da-a800-7000-8000-000000000002","cwd":"/demo","source":"cli","timestamp":"2026-01-01T00:00:00Z"}}
"#;
    fs::write(
        sessions.join("rollout-2026-01-01T00-00-00-019b76da-a800-7000-8000-000000000002.jsonl.zst"),
        zstd::encode_all(&metadata[..], 1)?,
    )?;
    assert!(cass(home).args(["index", "--full"]).status()?.success());
    assert_eq!(
        recall(home, "spruce review", &[]).as_array().unwrap().len(),
        1
    );
    let prompts = recall(home, "maple", &[]);
    assert_eq!(prompts.as_array().unwrap().len(), 1);
    assert_eq!(prompts[0]["session"], "ses_root");
    assert_eq!(
        recall(home, "maple", &["--all"]).as_array().unwrap().len(),
        3
    );
    let db = Connection::open(store)?;
    db.execute_batch("UPDATE session_v2 SET parent_id=NULL WHERE id='ses_child'")?;
    assert!(cass(home).args(["index", "--full"]).status()?.success());
    assert_eq!(recall(home, "maple", &[]).as_array().unwrap().len(), 2);
    db.execute_batch("UPDATE session_v2 SET parent_id='ses_root' WHERE id='ses_child'")?;
    assert!(cass(home).args(["index", "--full"]).status()?.success());
    assert_eq!(recall(home, "maple", &[]).as_array().unwrap().len(), 1);
    let query = "archive cedar deployment";
    let hits = recall(home, query, &[]);
    let id = hits[0]["id"].as_str().unwrap();
    assert!(hits[0].get("excerpt").is_none());
    assert_eq!(
        recall(home, query, &["--read", id, "--reply"])[0]["excerpt"],
        "Finished."
    );
    assert_eq!(recall(home, "cedar absent", &[]), serde_json::json!([]));
    let sensitive = recall(home, "policy migration", &[]);
    let id = sensitive[0]["id"].as_str().unwrap();
    assert_eq!(
        recall(home, "policy migration", &["--read", id])[0]["excerpt"],
        "[withheld]"
    );
    Ok(())
}
