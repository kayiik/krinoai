//! Marketplace install state: which catalogue items are active on this desk.
//!
//! This is deliberately distinct from the add-on library (`addons`): an
//! item can be active, deactivated and re-activated without its library
//! rows or files being deleted. Deactivate only flips `status` and
//! detaches; only `remove` deletes library state.

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketplaceItemRow {
    pub item_id: String,
    pub catalogue: String,
    pub version: String,
    pub status: String,
    pub addon_id: Option<String>,
    pub agent_id: Option<String>,
    pub workflow_id: Option<String>,
    pub installed_at: i64,
    pub updated_at: i64,
}

fn marketplace_row(r: &rusqlite::Row) -> rusqlite::Result<MarketplaceItemRow> {
    Ok(MarketplaceItemRow {
        item_id: r.get(0)?,
        catalogue: r.get(1)?,
        version: r.get(2)?,
        status: r.get(3)?,
        addon_id: r.get(4)?,
        agent_id: r.get(5)?,
        workflow_id: r.get(6)?,
        installed_at: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

const MARKETPLACE_COLS: &str =
    "item_id,catalogue,version,status,addon_id,agent_id,workflow_id,installed_at,updated_at";

impl Store {
    pub fn marketplace_item(&self, id: &str) -> Result<Option<MarketplaceItemRow>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {MARKETPLACE_COLS} FROM marketplace_items WHERE item_id=?1"),
                [id],
                marketplace_row,
            )
            .optional()?)
    }

    pub fn marketplace_items(&self) -> Result<Vec<MarketplaceItemRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {MARKETPLACE_COLS} FROM marketplace_items ORDER BY item_id"
        ))?;
        let rows = st
            .query_map([], marketplace_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Insert or replace the install-state row for a catalogue item.
    /// `installed_at` is kept from the first install; `updated_at` moves.
    pub fn upsert_marketplace_item(&self, row: &MarketplaceItemRow) -> Result<()> {
        let now = now_ms();
        self.db().execute(
            "INSERT INTO marketplace_items(item_id,catalogue,version,status,addon_id,agent_id,workflow_id,installed_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(item_id) DO UPDATE SET catalogue=excluded.catalogue, version=excluded.version,
               status=excluded.status, addon_id=excluded.addon_id, agent_id=excluded.agent_id,
               workflow_id=excluded.workflow_id, updated_at=excluded.updated_at",
            params![
                row.item_id,
                row.catalogue,
                row.version,
                row.status,
                row.addon_id,
                row.agent_id,
                row.workflow_id,
                row.installed_at,
                now
            ],
        )?;
        Ok(())
    }

    pub fn set_marketplace_status(&self, id: &str, status: &str) -> Result<()> {
        let changed = self.db().execute(
            "UPDATE marketplace_items SET status=?2, updated_at=?3 WHERE item_id=?1",
            params![id, status, now_ms()],
        )?;
        if changed == 0 {
            return Err(not_found(format!("No marketplace item {id} is installed")));
        }
        Ok(())
    }

    pub fn delete_marketplace_item(&self, id: &str) -> Result<()> {
        self.db()
            .execute("DELETE FROM marketplace_items WHERE item_id=?1", [id])?;
        Ok(())
    }
}
