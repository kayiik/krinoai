//! Reusable findings, searchable so agents don't re-derive them.
use super::*;

fn knowledge_json(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?, "title": r.get::<_, String>(2)?,
        "body": r.get::<_, String>(3)?, "tags": r.get::<_, String>(4)?, "created_by": r.get::<_, String>(5)?,
        "at": rfc3339(r.get::<_, i64>(6)?), "workspace": r.get::<_, Option<String>>(7)?,
    }))
}

const K_SELECT: &str = "SELECT k.id,k.kind,k.title,k.body,k.tags,COALESCE(s.name,k.created_by),k.created_at,w.path
  FROM knowledge k LEFT JOIN sessions s ON s.id=k.created_by LEFT JOIN workspaces w ON w.id=k.workspace_id";

/// Quote each word so arbitrary text is a safe FTS5 query.
fn fts_query(q: &str) -> String {
    q.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|w| !w.is_empty())
        .take(12)
        .map(|w| format!("\"{}\"", w.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

impl Store {
    pub fn add_knowledge(&self, workspace_id: Option<i64>, kind: &str, title: &str, body: &str, tags: &str, by: &str) -> Result<i64> {
        self.tx(|c| Self::add_knowledge_in(c,workspace_id,kind,title,body,tags,by))
    }

    pub fn add_project_knowledge(&self, workspace: Option<&str>, kind: &str, title: &str, body: &str, tags: &str) -> Result<i64> {
        self.tx(|c| {
            let workspace=workspace.map(|path| Self::workspace_id_in(c,path)).transpose()?;
            Self::add_knowledge_in(c,workspace,kind,title,body,tags,"operator")
        })
    }

    fn add_knowledge_in(c: &Connection, workspace_id: Option<i64>, kind: &str, title: &str, body: &str, tags: &str, by: &str) -> Result<i64> {
        if title.trim().is_empty() || body.trim().is_empty() {
            return Err(bad("title and body are required"));
        }
            c.execute(
                "INSERT INTO knowledge(workspace_id,kind,title,body,tags,created_by,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![workspace_id, clip(kind, 40), clip(title, 300), clip(body, 20_000), clip(tags, 300), by, now_ms()],
            )?;
            let id = c.last_insert_rowid();
            Self::audit_in(c, by, "knowledge.add", &format!("K-{id}"), title)?;
            Ok(id)
    }

    pub fn search_knowledge(&self, query: &str, limit: i64) -> Result<Vec<Value>> {
        self.find_knowledge(None, query, limit)
    }

    pub fn search_project_knowledge(&self, workspace: i64, query: &str, limit: i64) -> Result<Vec<Value>> {
        self.find_knowledge(Some(workspace), query, limit)
    }

    fn find_knowledge(&self, workspace: Option<i64>, query: &str, limit: i64) -> Result<Vec<Value>> {
        let limit = limit.clamp(1, 100);
        let db = self.db();
        let q = fts_query(query);
        if q.is_empty() {
            let mut st = db.prepare(&format!(
                "{K_SELECT} WHERE (?1 IS NULL OR k.workspace_id=?1 OR k.workspace_id IS NULL) ORDER BY k.id DESC LIMIT ?2"
            ))?;
            let rows = st
                .query_map(params![workspace, limit], knowledge_json)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            return Ok(rows);
        }
        let mut st = db.prepare(&format!(
            "{K_SELECT} JOIN knowledge_fts f ON f.rowid=k.id WHERE knowledge_fts MATCH ?1
             AND (?2 IS NULL OR k.workspace_id=?2 OR k.workspace_id IS NULL)
             ORDER BY bm25(knowledge_fts) LIMIT ?3"
        ))?;
        let rows = st
            .query_map(params![q, workspace, limit], knowledge_json)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use crate::store::test_store;
    #[test]
    fn search_finds_by_words() {
        let (s, _d) = test_store();
        s.add_knowledge(None, "finding", "Migration ordering", "Ordering is checksummed, not timestamped", "db", "S1").unwrap();
        s.add_knowledge(None, "gotcha", "Flaky test", "network timeouts in CI", "", "S2").unwrap();
        let hits = s.search_knowledge("checksummed \"order", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["title"], "Migration ordering");
        assert_eq!(s.search_knowledge("", 10).unwrap().len(), 2);
    }
}
