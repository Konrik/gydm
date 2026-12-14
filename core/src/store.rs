//! Очередь и прогресс в SQLite (`state.db`): переживают перезапуск и сбой питания.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use rusqlite::{Connection, OptionalExtension, params};

use crate::engine::api::{JobMeta, LogEntry, LogLevel};
use crate::model::{ConflictMode, FileStatus, JobId, JobState, LinkRef};
use crate::tree::{JobTree, Node};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS jobs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    link        TEXT NOT NULL,
    url         TEXT NOT NULL,
    provider    TEXT NOT NULL,
    name        TEXT NOT NULL,
    dest        TEXT NOT NULL,
    conflict    TEXT NOT NULL,
    make_sub    INTEGER NOT NULL,
    state       TEXT NOT NULL,
    position    INTEGER NOT NULL,
    created     TEXT NOT NULL,
    finished    TEXT,
    error       TEXT,
    retry_at    TEXT,
    tree_name   TEXT,
    single_file INTEGER NOT NULL DEFAULT 0,
    note        TEXT,
    spent       INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS nodes (
    job_id      INTEGER NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    id          INTEGER NOT NULL,
    parent_id   INTEGER,
    depth       INTEGER NOT NULL,
    end_id      INTEGER NOT NULL,
    name        TEXT NOT NULL,
    local       TEXT NOT NULL,
    remote      TEXT NOT NULL,
    is_dir      INTEGER NOT NULL,
    size        INTEGER,
    md5         TEXT,
    sha256      TEXT,
    selected    INTEGER NOT NULL,
    status      TEXT NOT NULL,
    done        INTEGER NOT NULL DEFAULT 0,
    etag        TEXT,
    owned       TEXT,
    error       TEXT,
    attempts    INTEGER NOT NULL DEFAULT 0,
    seq         INTEGER NOT NULL,
    skip_reason TEXT,
    unpack      INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (job_id, id)
);
CREATE TABLE IF NOT EXISTS log (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id  INTEGER,
    time    TEXT NOT NULL,
    level   TEXT NOT NULL,
    text    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS log_job ON log(job_id, id);
"#;

pub struct Store {
    conn: Connection,
    pub path: PathBuf,
}

pub type StoreResult<T> = rusqlite::Result<T>;

impl Store {
    pub fn open(path: &Path) -> StoreResult<Store> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        Self::init(conn, path.to_path_buf())
    }

    pub fn memory() -> StoreResult<Store> {
        Self::init(Connection::open_in_memory()?, PathBuf::from(":memory:"))
    }

    fn init(conn: Connection, path: PathBuf) -> StoreResult<Store> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        // базы прошлых версий: добавить новые столбцы
        let has_spent = conn.prepare("SELECT spent FROM jobs LIMIT 0").is_ok();
        if !has_spent {
            conn.execute_batch("ALTER TABLE jobs ADD COLUMN spent INTEGER NOT NULL DEFAULT 0")?;
        }
        if conn.prepare("SELECT owned FROM nodes LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE nodes ADD COLUMN owned TEXT")?;
        }
        Ok(Store { conn, path })
    }

    pub fn insert_job(&self, m: &JobMeta) -> StoreResult<JobId> {
        let link = serde_json::to_string(&m.link).unwrap_or_default();
        self.conn.execute(
            "INSERT INTO jobs (link, url, provider, name, dest, conflict, make_sub, state, position, created, finished, error, retry_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                link,
                m.link.url,
                m.link.provider.as_str(),
                m.name,
                m.dest.to_string_lossy(),
                m.conflict.as_str(),
                m.make_sub,
                m.state.as_str(),
                m.position,
                m.created.to_rfc3339(),
                m.finished.map(|t| t.to_rfc3339()),
                m.error,
                m.retry_at.map(|t| t.to_rfc3339()),
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_job(&self, m: &JobMeta) -> StoreResult<()> {
        Self::write_meta(&self.conn, m)
    }

    fn write_meta(conn: &Connection, m: &JobMeta) -> StoreResult<()> {
        conn.execute(
            "UPDATE jobs SET name=?2, dest=?3, conflict=?4, make_sub=?5, state=?6, position=?7, finished=?8, error=?9, retry_at=?10,
                    spent=?11
             WHERE id=?1",
            params![
                m.id,
                m.name,
                m.dest.to_string_lossy(),
                m.conflict.as_str(),
                m.make_sub,
                m.state.as_str(),
                m.position,
                m.finished.map(|t| t.to_rfc3339()),
                m.error,
                m.retry_at.map(|t| t.to_rfc3339()),
                m.spent_secs as i64,
            ],
        )?;
        Ok(())
    }

    pub fn set_positions(&self, order: &[(JobId, i64)]) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare("UPDATE jobs SET position=?2 WHERE id=?1")?;
            for (id, pos) in order {
                st.execute(params![id, pos])?;
            }
        }
        tx.commit()
    }

    pub fn delete_job(&self, id: JobId) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("DELETE FROM nodes WHERE job_id=?1", [id])?;
        tx.execute("DELETE FROM log WHERE job_id=?1", [id])?;
        tx.execute("DELETE FROM jobs WHERE id=?1", [id])?;
        tx.commit()
    }

    /// Сохранить дерево целиком (после чтения ссылки или обновления списка).
    pub fn save_tree(&self, job: JobId, tree: &JobTree) -> StoreResult<()> {
        self.write_tree(job, tree, None)
    }
    pub fn save_snapshot(&self, meta: &JobMeta, tree: &JobTree) -> StoreResult<()> {
        self.write_tree(meta.id, tree, Some(meta))
    }
    fn write_tree(&self, job: JobId, tree: &JobTree, meta: Option<&JobMeta>) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        if let Some(m) = meta {
            Self::write_meta(&tx, m)?;
        }
        tx.execute(
            "UPDATE jobs SET tree_name=?2, single_file=?3, note=?4 WHERE id=?1",
            params![job, tree.name, tree.single_file, tree.note],
        )?;
        tx.execute("DELETE FROM nodes WHERE job_id=?1", [job])?;
        {
            let mut st = tx.prepare(
                "INSERT INTO nodes (job_id, id, parent_id, depth, end_id, name, local, remote, is_dir, size, md5, sha256,
                                    selected, status, done, error, attempts, seq, skip_reason, unpack, owned)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
            )?;
            for n in &tree.nodes {
                st.execute(params![
                    job,
                    n.id,
                    n.parent,
                    n.depth,
                    n.end,
                    n.name,
                    n.local,
                    n.remote,
                    n.is_dir,
                    n.size.map(|s| s as i64),
                    n.md5,
                    n.sha256,
                    n.selected,
                    n.status.as_str(),
                    n.done as i64,
                    n.error,
                    n.attempts,
                    n.seq,
                    n.skip_reason,
                    n.unpack,
                    serde_json::to_string(&n.owned).ok(),
                ])?;
            }
        }
        tx.commit()
    }

    /// Сохранить изменения файлов: галочка, статус, байты, ошибка.
    pub fn update_nodes<'a>(&self, job: JobId, nodes: impl IntoIterator<Item = &'a Node>) -> StoreResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare(
                "UPDATE nodes SET selected=?3, status=?4, done=?5, error=?6, attempts=?7, seq=?8, owned=?9 WHERE job_id=?1 AND id=?2",
            )?;
            for n in nodes {
                st.execute(params![
                    job,
                    n.id,
                    n.selected,
                    n.status.as_str(),
                    n.done as i64,
                    n.error,
                    n.attempts,
                    n.seq,
                    serde_json::to_string(&n.owned).ok()
                ])?;
            }
        }
        tx.commit()
    }

    /// Все загрузки по порядку очереди, с деревьями.
    pub fn load_jobs(&self) -> StoreResult<Vec<(JobMeta, Option<JobTree>)>> {
        let mut st = self.conn.prepare(
            "SELECT id, link, name, dest, conflict, make_sub, state, position, created, finished, error, retry_at,
                    tree_name, single_file, note, spent
             FROM jobs ORDER BY position, id",
        )?;
        let rows = st.query_map([], |r| {
            let link: String = r.get(1)?;
            let meta = JobMeta {
                id: r.get(0)?,
                link: serde_json::from_str::<LinkRef>(&link).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(e))
                })?,
                name: r.get(2)?,
                dest: PathBuf::from(r.get::<_, String>(3)?),
                conflict: ConflictMode::from_code(&r.get::<_, String>(4)?),
                make_sub: r.get(5)?,
                state: JobState::from_code(&r.get::<_, String>(6)?),
                position: r.get(7)?,
                created: parse_time(r.get::<_, String>(8)?).unwrap_or_else(Local::now),
                finished: r.get::<_, Option<String>>(9)?.and_then(parse_time),
                error: r.get(10)?,
                retry_at: r.get::<_, Option<String>>(11)?.and_then(parse_time),
                spent_secs: r.get::<_, i64>(15)?.max(0) as u64,
            };
            let tree_name: Option<String> = r.get(12)?;
            let single: bool = r.get(13)?;
            let note: Option<String> = r.get(14)?;
            Ok((meta, tree_name, single, note))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (meta, tree_name, single_file, note) = match row {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!("пропускаю повреждённую загрузку в базе: {e}");
                    continue;
                }
            };
            let tree = match tree_name {
                Some(name) => {
                    let nodes = self.load_nodes(meta.id)?;
                    Some(JobTree { name, single_file, note, nodes, ..Default::default() })
                }
                None => None,
            };
            out.push((meta, tree));
        }
        Ok(out)
    }

    fn load_nodes(&self, job: JobId) -> StoreResult<Vec<Node>> {
        let mut st = self.conn.prepare(
            "SELECT id, parent_id, depth, end_id, name, local, remote, is_dir, size, md5, sha256, selected, status, done,
                    error, attempts, seq, skip_reason, unpack, owned
             FROM nodes WHERE job_id=?1 ORDER BY id",
        )?;
        let rows = st.query_map([job], |r| {
            Ok(Node {
                id: r.get(0)?,
                parent: r.get(1)?,
                depth: r.get(2)?,
                end: r.get(3)?,
                name: r.get(4)?,
                local: r.get(5)?,
                remote: r.get(6)?,
                is_dir: r.get(7)?,
                size: r.get::<_, Option<i64>>(8)?.map(|s| s as u64),
                md5: r.get(9)?,
                sha256: r.get(10)?,
                selected: r.get(11)?,
                status: FileStatus::from_code(&r.get::<_, String>(12)?),
                done: r.get::<_, i64>(13)? as u64,
                error: r.get(14)?,
                attempts: r.get(15)?,
                seq: r.get(16)?,
                skip_reason: r.get(17)?,
                unpack: r.get(18)?,
                owned: r.get::<_, Option<String>>(19)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
                fresh: false,
            })
        })?;
        rows.collect()
    }

    pub fn add_log(&self, e: &LogEntry) -> StoreResult<()> {
        self.conn.execute(
            "INSERT INTO log (job_id, time, level, text) VALUES (?1, ?2, ?3, ?4)",
            params![e.job, e.time.to_rfc3339(), e.level.as_str(), e.text],
        )?;
        Ok(())
    }

    /// Последние записи журнала загрузки, по времени.
    pub fn load_log(&self, job: JobId, limit: usize) -> StoreResult<Vec<LogEntry>> {
        let mut st =
            self.conn.prepare("SELECT time, level, text FROM log WHERE job_id=?1 ORDER BY id DESC LIMIT ?2")?;
        let rows = st.query_map(params![job, limit as i64], |r| {
            Ok(LogEntry {
                job: Some(job),
                time: parse_time(r.get::<_, String>(0)?).unwrap_or_else(Local::now),
                level: LogLevel::from_code(&r.get::<_, String>(1)?),
                text: r.get(2)?,
            })
        })?;
        let mut v: Vec<LogEntry> = rows.collect::<StoreResult<_>>()?;
        v.reverse();
        Ok(v)
    }

    pub fn job_exists(&self, id: JobId) -> StoreResult<bool> {
        Ok(self.conn.query_row("SELECT 1 FROM jobs WHERE id=?1", [id], |_| Ok(())).optional()?.is_some())
    }
}

fn parse_time(s: String) -> Option<DateTime<Local>> {
    DateTime::parse_from_rfc3339(&s).ok().map(|t| t.with_timezone(&Local))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LinkKind, ProviderId, RemoteNode, Tree};

    fn meta() -> JobMeta {
        JobMeta {
            id: 0,
            link: LinkRef {
                provider: ProviderId::Yandex,
                url: "https://disk.yandex.ru/d/abc".into(),
                key: "https://disk.yandex.ru/d/abc".into(),
                base: String::new(),
                kind: LinkKind::Unknown,
            },
            name: "Съёмка".into(),
            dest: PathBuf::from("/tmp/x"),
            make_sub: true,
            conflict: ConflictMode::Resume,
            state: JobState::Queued,
            position: 3,
            created: Local::now(),
            finished: None,
            error: None,
            retry_at: None,
            spent_secs: 0,
        }
    }

    #[test]
    fn jobs_and_trees_roundtrip() {
        let s = Store::memory().unwrap();
        let mut m = meta();
        m.id = s.insert_job(&m).unwrap();
        let mut tree = JobTree::from_remote(&Tree {
            name: "Съёмка".into(),
            items: vec![RemoteNode::dir("1", "/1", vec![RemoteNode::file("a.mov", "/1/a.mov", Some(5))])],
            ..Default::default()
        });
        s.save_tree(m.id, &tree).unwrap();
        tree.nodes[1].status = FileStatus::Done;
        tree.nodes[1].done = 5;
        s.update_nodes(m.id, [&tree.nodes[1]]).unwrap();
        m.state = JobState::Running;
        s.update_job(&m).unwrap();
        s.add_log(&LogEntry {
            job: Some(m.id), time: Local::now(), level: LogLevel::Info, text: "Готово".into()
        })
        .unwrap();

        let loaded = s.load_jobs().unwrap();
        assert_eq!(loaded.len(), 1);
        let (lm, lt) = &loaded[0];
        assert_eq!(lm.state, JobState::Running);
        assert_eq!(lm.link, m.link);
        assert_eq!(lt.as_ref().unwrap(), &tree);
        assert_eq!(s.load_log(m.id, 10).unwrap()[0].text, "Готово");

        s.delete_job(m.id).unwrap();
        assert!(s.load_jobs().unwrap().is_empty());
    }
}
