use crate::Db;
use anyhow::{Context, Result};
use canban_types::ProjectAutopilot;
use rusqlite::{OptionalExtension, params};

impl Db<'_> {
    pub fn list_project_autopilots(&self) -> Result<Vec<ProjectAutopilot>> {
        let mut stmt = self.conn.prepare(
            "SELECT data FROM project_autopilots ORDER BY updated_at DESC, project_id ASC",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            let ap: ProjectAutopilot =
                serde_json::from_str(&raw).context("decode project_autopilot row")?;
            out.push(ap);
        }
        Ok(out)
    }

    pub fn get_project_autopilot(&self, project_id: &str) -> Result<Option<ProjectAutopilot>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT data FROM project_autopilots WHERE project_id = ?1",
                params![project_id],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|s| serde_json::from_str(&s).context("decode project_autopilot row"))
            .transpose()
    }

    pub fn upsert_project_autopilot(&self, autopilot: &ProjectAutopilot) -> Result<()> {
        let data = serde_json::to_string(autopilot).context("encode project_autopilot row")?;
        self.conn.execute(
            "INSERT INTO project_autopilots (project_id, data, updated_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(project_id) DO UPDATE SET \
               data = excluded.data, \
               updated_at = excluded.updated_at",
            params![autopilot.project_id, data, autopilot.updated_at as i64],
        )?;
        Ok(())
    }

    pub fn delete_project_autopilot(&self, project_id: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM project_autopilots WHERE project_id = ?1",
            params![project_id],
        )?;
        Ok(changed > 0)
    }
}
