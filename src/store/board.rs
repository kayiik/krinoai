//! GitHub Projects board mapping for a Connection (#93).
//!
//! A connection may be mapped to ONE GitHub Projects (v2) board. That
//! mapping is the boundary: every board read or write goes through
//! the helpers here, which refuse any project or item id that is not
//! on the mapped board, even when the grant behind the token (an
//! OAuth `project` scope, a wide App installation) would allow more.
//!
//! Verification reads, never writes: read the selected account's
//! identity and compare it to the stored account, read the mapped
//! board, and check write capability by permission (the board's
//! `viewerCanUpdate` AND the token's own write capability: the OAuth
//! `project` scope, or the App installation's projects permission).
//! Krino never mutates board data to verify; a real write is first
//! exercised by the Pilot 2 writeback. Nothing here stores or returns
//! a token; the mapping row holds only the project node id, its
//! public title/number/owner and the last verification report.
use super::*;
use crate::github;

const Q_BOARD: &str = "query($id:ID!){node(id:$id){__typename ... on ProjectV2{id number title url viewerCanUpdate owner{__typename ... on User{login} ... on Organization{login}} items(first:1){totalCount}}}}";
const Q_ITEMS: &str = "query($id:ID!,$cursor:String){node(id:$id){__typename ... on ProjectV2{id items(first:100,after:$cursor){pageInfo{hasNextPage endCursor} nodes{id type content{__typename ... on DraftIssue{title} ... on Issue{title url} ... on PullRequest{title url}}}}}}}";
const Q_OWNER_BOARDS: &str = "query($login:String!,$cursor:String){repositoryOwner(login:$login){... on ProjectV2Owner{projectsV2(first:50,after:$cursor){pageInfo{hasNextPage endCursor} nodes{id number title url}}}}}";
/// Board pages read per call (50 boards each). Past this the list is cut and reported as truncated.
const MAX_BOARD_PAGES: usize = 20;
pub(super) const Q_ITEM: &str = "query($id:ID!){node(id:$id){__typename ... on ProjectV2Item{id type project{id} content{__typename ... on DraftIssue{title} ... on Issue{title url} ... on PullRequest{title url}}}}}";

/// Scopes that a board-only grant needs. Anything else in the
/// token's grant is "wider than the mapped board" (still allowed by
/// GitHub, never used by Krino for boards).
/// Item pages read per call (100 items each).
const MAX_ITEM_PAGES: usize = 10;

const BOARD_SCOPES: [&str; 3] = ["read:user", "project", "read:project"];

/// OAuth scopes for a new connection: a draft-only Projects setup
/// asks for Projects and identity only, never repository access.
pub fn oauth_scopes(public_only: bool, draft_only: bool) -> Vec<String> {
    let scopes: &[&str] = if draft_only {
        &["read:user", "project"]
    } else if public_only {
        &["public_repo", "read:user"]
    } else {
        &["repo", "read:user"]
    };
    scopes.iter().map(|s| (*s).to_owned()).collect()
}

pub(super) fn board_err(status: u16, code: &str, message: impl Into<String>) -> Error {
    Error::new(status, code, message)
}

pub(super) fn valid_node_id(id: &str, prefix: &str) -> bool {
    id.starts_with(prefix)
        && id.len() <= 100
        && id.len() > prefix.len()
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(super) struct BoardRow {
    pub(super) project_id: String,
    owner: Option<String>,
    number: Option<i64>,
    title: Option<String>,
    url: Option<String>,
    draft_only: bool,
    pub(super) verified: Value,
    mapped_at: i64,
    reverify: bool,
    proven_generation: u64,
}

fn board_row_in(c: &Connection, id: &str) -> Result<Option<BoardRow>> {
    Ok(c.query_row(
        "SELECT project_id,owner,number,title,url,draft_only,verified,mapped_at,reverify,proven_generation FROM connection_boards WHERE connection_id=?1",
        [id],
        |r| {
            Ok(BoardRow {
                project_id: r.get(0)?,
                owner: r.get(1)?,
                number: r.get(2)?,
                title: r.get(3)?,
                url: r.get(4)?,
                draft_only: r.get::<_, i64>(5)? != 0,
                verified: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(Value::Null),
                mapped_at: r.get(7)?,
                reverify: r.get::<_, i64>(8)? != 0,
                proven_generation: r.get::<_, i64>(9)? as u64,
            })
        },
    )
    .optional()?)
}

impl BoardRow {
    fn to_json(&self) -> Value {
        json!({
            "project_id": self.project_id, "owner": self.owner, "number": self.number,
            "title": self.title, "url": self.url, "draft_only": self.draft_only,
            "mapped_at": rfc3339(self.mapped_at), "verification": self.verified,
            "reverify_required": self.reverify,
        })
    }
}

pub(super) fn content_title(item: &Value) -> Value {
    json!({
        "id": item["id"], "type": item["type"],
        "content_type": item["content"]["__typename"],
        "title": item["content"]["title"], "url": item["content"]["url"],
    })
}

pub(super) fn board_json_in(c: &Connection, id: &str) -> Result<Value> {
    let Some(board) = board_row_in(c, id)? else { return Ok(Value::Null) };
    let mut json = board.to_json();
    // The designated Result field, read back so the UI can show what is chosen.
    let field: Option<(String, String)> = c
        .query_row(
            "SELECT field_id,field_name FROM connection_board_fields WHERE connection_id=?1 AND project_id=?2",
            params![id, board.project_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    json["result_field"] = field.map(|(field_id, name)| json!({"field_id": field_id, "name": name})).unwrap_or(Value::Null);
    Ok(json)
}


#[cfg(test)]
thread_local! {
    /// Test hook run between the token fetch and the proof re-check.
    pub(crate) static TEST_AFTER_TOKEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

impl Store {
    /// The mapped board as public JSON, or null when unmapped.
    pub fn connection_board_json(&self, id: &str) -> Result<Value> {
        board_json_in(&self.db(), id)
    }

    /// The mapping row, whatever its proof state (verification itself).
    pub(super) fn mapped_board_row(&self, id: &str) -> Result<BoardRow> {
        board_row_in(&self.db(), id)?.ok_or_else(|| {
            board_err(409, "BOARD_NOT_MAPPED", format!("Connection {id} has no mapped GitHub Projects board"))
        })
    }

    /// The mapping a board read may use. `generation` is the
    /// credential generation captured BEFORE the token was fetched:
    /// the proof must be for exactly that generation, the connection's
    /// credentials must still be at it, and no re-verify may be
    /// pending. Anything else is refused.
    fn proven_board(&self, id: &str, generation: u64) -> Result<BoardRow> {
        let db = self.db();
        let board = board_row_in(&db, id)?.ok_or_else(|| {
            board_err(409, "BOARD_NOT_MAPPED", format!("Connection {id} has no mapped GitHub Projects board"))
        })?;
        let current = Self::cred_generation_in(&db, id)?;
        if board.reverify || board.proven_generation != generation || current != generation {
            return Err(board_err(
                409,
                "BOARD_REVERIFY_REQUIRED",
                "The connection's credentials changed; test the connection to re-verify the selected account and board",
            ));
        }
        Ok(board)
    }

    /// Token first (with the generation captured before it), then the
    /// proof is re-checked against that generation immediately before
    /// any board network read.
    pub(super) fn token_and_proven_board(&self, id: &str) -> Result<(String, BoardRow)> {
        let (token, board, _) = self.token_and_proven_board_gen(id)?;
        Ok((token, board))
    }

    /// Re-run the generation-bound proof check (before a mutation).
    pub(super) fn recheck_proof(&self, id: &str, generation: u64) -> Result<BoardRow> {
        self.proven_board(id, generation)
    }

    /// As `token_and_proven_board`, also returning the generation the
    /// proof was checked against (for a later commit check).
    pub(super) fn token_and_proven_board_gen(&self, id: &str) -> Result<(String, BoardRow, u64)> {
        let generation = self.credential_generation(id)?;
        let token = self.github_token(id)?;
        #[cfg(test)]
        if let Some(hook) = TEST_AFTER_TOKEN.with(|h| h.borrow_mut().take()) {
            hook();
        }
        let board = self.proven_board(id, generation)?;
        Ok((token, board, generation))
    }

    /// The identity behind the freshly minted token, compared to the
    /// account this connection was selected for. Returns
    /// (identity json, granted scopes, wider_than_board, token write
    /// capability, basis naming which check decides token capability).
    fn board_identity(
        &self,
        row: &ConnectionRow,
        token: &str,
        allow_bind: bool,
    ) -> Result<(Value, Vec<String>, bool, bool, &'static str)> {
        let (login, account_id, scopes, wider, token_write, basis) = if row.auth_kind == "oauth" {
            let (user, scopes) = github::api_get_scopes(token, "/user")?;
            // A classic OAuth token (`gho_`) reports its scopes:
            // `read:project` alone is read-only, write needs `project`.
            // A GitHub App user-to-server token (`ghu_`) or fine-grained
            // token has no OAuth scopes: GitHub sends an EMPTY
            // `X-OAuth-Scopes` header (or none), so an empty list is not
            // "no write". Its capability is the app permission
            // intersected with the user's, which the board's
            // `viewerCanUpdate` already reflects, so that decides.
            // Fail closed: only a verified `ghu_` token with an empty or
            // missing header takes the user-to-server path. Any other
            // token with no scopes is read-only.
            let user_to_server = token.starts_with("ghu_") && scopes.as_ref().is_none_or(|l| l.is_empty());
            match scopes {
                _ if user_to_server => (
                    user["login"].as_str().map(str::to_owned),
                    user["id"].as_i64(),
                    vec![],
                    false,
                    true,
                    "viewer_can_update (user-to-server token, no OAuth scopes)",
                ),
                Some(list) => {
                    let wider = list.iter().any(|s| !BOARD_SCOPES.contains(&s.as_str()));
                    let token_write = list.iter().any(|s| s == "project");
                    (
                        user["login"].as_str().map(str::to_owned),
                        user["id"].as_i64(),
                        list,
                        wider,
                        token_write,
                        "oauth_scope_project+viewer_can_update",
                    )
                }
                // Unknown token type with no scopes header: never write.
                None => (
                    user["login"].as_str().map(str::to_owned),
                    user["id"].as_i64(),
                    vec![],
                    false,
                    false,
                    "oauth_scope_project+viewer_can_update",
                ),
            }
        } else {
            let vault = self.secret_vault()?;
            let app_id = row.app_id.clone().ok_or_else(|| bad("GitHub App connection has no app_id"))?;
            let installation_id = row
                .installation_id
                .ok_or_else(|| bad("GitHub App connection has no installation_id"))?;
            let key = {
                let db = self.db();
                Self::connection_secret_in(&vault, &db, &row.id, "app_private_key")?
                    .ok_or_else(|| bad("GitHub App connection has no private key"))?
            };
            let jwt = github::sign_app_jwt(&app_id, &key)?;
            let inst = github::api_get(&jwt, &format!("/app/installations/{installation_id}"))?;
            // The installation token itself must work too.
            github::api_get(token, "/installation/repositories")?;
            let wider = inst["repository_selection"].as_str() == Some("all");
            let token_write = matches!(
                inst["permissions"]["organization_projects"].as_str(),
                Some("write") | Some("admin")
            );
            (
                inst["account"]["login"].as_str().map(str::to_owned),
                inst["account"]["id"].as_i64(),
                vec![],
                wider,
                token_write,
                "app_installation_permission+viewer_can_update",
            )
        };
        // The stable account id is the proof. Observed id absent, or
        // different from the stored selection, is a mismatch; a stored
        // login must also match when both are known.
        let mismatch = |observed: Option<&str>| {
            board_err(
                409,
                "CONNECTION_ACCOUNT_MISMATCH",
                format!(
                    "The token authenticates as {}, not the selected account {}",
                    observed.unwrap_or("an unknown account"),
                    row.account_login.as_deref().unwrap_or("?")
                ),
            )
        };
        let (Some(got_id), Some(got_login)) = (account_id, login.as_deref()) else {
            return Err(mismatch(login.as_deref()));
        };
        if let Some(want_login) = &row.account_login {
            if !want_login.eq_ignore_ascii_case(got_login) {
                return Err(mismatch(Some(got_login)));
            }
        }
        let identity_basis = match row.account_id {
            Some(want) if want == got_id => "account_id_match",
            Some(_) => return Err(mismatch(Some(got_login))),
            None if allow_bind => "bound_at_mapping",
            None => {
                return Err(board_err(
                    409,
                    "CONNECTION_IDENTITY_UNBOUND",
                    "This connection has no stored account id to verify against; map the board again to bind the observed account",
                ))
            }
        };
        Ok((
            json!({"login": got_login, "id": got_id, "basis": identity_basis}),
            scopes,
            wider,
            token_write,
            basis,
        ))
    }

    /// Proof against the actual board: a valid token (cached, or
    /// renewed once under the per-connection lock), selected account
    /// identity, board read, and a non-mutating write-capability
    /// check. Returns the report (a read-only grant is `write:false`
    /// in the report, not an error); errors are for things that make
    /// the board unusable at all.
    fn board_check(&self, id: &str, project_id: &str, allow_bind: bool) -> Result<(Value, u64)> {
        let row = self.connection(id)?;
        // Capture the credential generation BEFORE the token: a proof
        // is only valid for the generation it started under.
        let generation = self.credential_generation(id)?;
        let token = self.github_token(id)?;
        let (identity, granted_scopes, wider, token_write, basis) = self.board_identity(&row, &token, allow_bind)?;
        let data = github::graphql(&token, Q_BOARD, json!({"id": project_id}))?;
        let node = &data["node"];
        if node.is_null() || node["__typename"].as_str() != Some("ProjectV2") {
            return Err(board_err(404, "BOARD_NOT_FOUND", "The mapped id is not a GitHub Projects board this connection can read"));
        }
        if node["id"].as_str() != Some(project_id) {
            return Err(board_err(409, "BOARD_OUT_OF_BOUNDS", "GitHub returned a different board than the one mapped"));
        }
        let title = node["title"].as_str().unwrap_or("").to_owned();
        let write_error = if node["viewerCanUpdate"].as_bool() != Some(true) {
            Some("This connection can read the board but has no write access (the account cannot update it)")
        } else if !token_write {
            Some("This connection can read the board but its grant has no Projects write permission")
        } else {
            None
        };
        let write = write_error.is_none();
        Ok((json!({
            "ok": write,
            "checked_at": rfc3339(now_ms()),
            "token_valid": true,
            "identity": identity,
            "read": true,
            "basis": basis,
            "write": if write { json!("verified_by_permission") } else { json!(false) },
            "write_error": write_error,
            "wider_than_board": wider,
            "granted_scopes": granted_scopes,
            "board": {
                "project_id": project_id, "number": node["number"], "title": title,
                "url": node["url"], "owner": node["owner"]["login"],
                "item_count": node["items"]["totalCount"],
            },
        }), generation))
    }

    /// Map this connection to one board (by its GitHub node id). The
    /// board is read from GitHub first, so only a board the selected
    /// account can actually see can be mapped; the recorded title,
    /// number and owner come from GitHub, not from the caller.
    pub fn map_connection_board(&self, id: &str, body: &Value, actor: &str) -> Result<Value> {
        let project_id = body
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !valid_node_id(project_id, "PVT_") {
            return Err(bad("project_id must be a GitHub Projects node id (PVT_...)"));
        }
        let draft_only = body.get("draft_only").and_then(Value::as_bool).unwrap_or(false);
        let row = self.connection(id)?;
        if row.status != "active" {
            return Err(board_err(409, "CONNECTION_NOT_GRANTED", format!("Connection {id} is {}", row.status)));
        }
        let (report, generation) = self.board_check(id, project_id, true)?;
        let b = &report["board"];
        self.tx(|c| {
            // Re-check inside the transaction: a revoke that landed
            // while GitHub was being read must not get a mapping back.
            let now_row = Self::connection_in(c, id)?;
            if now_row.status != "active" {
                return Err(board_err(409, "CONNECTION_REVOKED", format!("Connection {id} is {}", now_row.status)));
            }
            // A proof made under an older credential generation can
            // never create or refresh a mapping.
            if Self::cred_generation_in(c, id)? != generation {
                return Err(board_err(409, "CONNECTION_CREDENTIAL_CHANGED", "The connection's credentials were rotated during verification; retry"));
            }
            if report["identity"]["basis"] == "bound_at_mapping" {
                // Operator-initiated mapping binds the observed account.
                c.execute(
                    "UPDATE connections SET account_id=?2, account_login=COALESCE(account_login,?3) WHERE id=?1 AND account_id IS NULL",
                    params![id, report["identity"]["id"].as_i64(), report["identity"]["login"].as_str()],
                )?;
                Self::audit_in(c, actor, "connection.account_bound", id, &report["identity"].to_string())?;
            }
            let previous: Option<String> = c
                .query_row("SELECT project_id FROM connection_boards WHERE connection_id=?1", [id], |r| r.get(0))
                .optional()?;
            if previous.as_deref().is_some_and(|p| p != project_id) {
                // Remapped to another board: the old board's field and links no longer apply.
                Self::tracker_clear_connection_in(c, id)?;
            }
            c.execute(
                "INSERT INTO connection_boards(connection_id,project_id,owner,number,title,url,draft_only,verified,mapped_at,proven_generation)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                 ON CONFLICT(connection_id) DO UPDATE SET project_id=?2,owner=?3,number=?4,title=?5,url=?6,draft_only=?7,verified=?8,mapped_at=?9,reverify=0,proven_generation=?10",
                params![
                    id, project_id, b["owner"].as_str(), b["number"].as_i64(), b["title"].as_str(),
                    b["url"].as_str(), draft_only as i64, report.to_string(), now_ms(), generation as i64
                ],
            )?;
            Self::audit_in(c, actor, "connection.board_mapped", id, &json!({"project_id": project_id, "draft_only": draft_only}).to_string())?;
            Ok(())
        })?;
        self.notify();
        self.connection_board_json(id)
    }

    pub fn unmap_connection_board(&self, id: &str, actor: &str) -> Result<()> {
        self.tx(|c| {
            Self::connection_in(c, id)?;
            // The designated field and item links belong to the old board.
            Self::tracker_clear_connection_in(c, id)?;
            c.execute("DELETE FROM connection_boards WHERE connection_id=?1", [id])?;
            Self::audit_in(c, actor, "connection.board_unmapped", id, "")?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    /// Re-run the board proof for a mapped connection and record it.
    /// Ok only when the board can be read AND written; the report is
    /// stored either way and `last_error` says why a refusal happened.
    pub(crate) fn verify_mapped_board(&self, id: &str) -> Result<()> {
        let board = self.mapped_board_row(id)?;
        let outcome = self.board_check(id, &board.project_id, false);
        let (report, generation, result) = match outcome {
            Ok((report, g)) if report["ok"] == json!(true) => (report, Some(g), Ok(())),
            Ok((report, g)) => {
                let msg = report["write_error"].as_str().unwrap_or("Board write was refused").to_owned();
                (report, Some(g), Err(board_err(403, "BOARD_ACCESS_DENIED", msg)))
            }
            Err(e) => (
                json!({"ok": false, "checked_at": rfc3339(now_ms()), "error": e.message, "code": e.code}),
                None,
                Err(e),
            ),
        };
        let proved = report["ok"] == json!(true);
        let stale = self.tx(|c| {
            // Only a proof for the CURRENT credential generation may
            // be recorded or clear the re-verify flag.
            if let Some(g) = generation {
                if Self::cred_generation_in(c, id)? != g {
                    return Ok(true);
                }
            }
            c.execute(
                "UPDATE connection_boards SET verified=?3, reverify=CASE WHEN ?4=1 THEN 0 ELSE reverify END, proven_generation=CASE WHEN ?4=1 THEN ?5 ELSE proven_generation END WHERE connection_id=?1 AND project_id=?2",
                params![id, board.project_id, report.to_string(), proved as i64, generation.unwrap_or(0) as i64],
            )?;
            Ok(false)
        })?;
        if stale {
            return Err(board_err(409, "CONNECTION_CREDENTIAL_CHANGED", "The connection's credentials were rotated during verification; retry"));
        }
        result
    }

    /// Items on the mapped board with their exact item ids, paged
    /// (100 a page, at most `MAX_ITEM_PAGES` pages). The bool is
    /// `truncated`: more items exist than were returned. A
    /// caller-supplied `project_id` must be the mapped board.
    pub fn board_items(&self, id: &str, project_id: Option<&str>) -> Result<(Vec<Value>, bool)> {
        let mapped = self.mapped_board_row(id)?;
        if let Some(p) = project_id {
            if p != mapped.project_id {
                return Err(board_err(403, "BOARD_OUT_OF_BOUNDS", "That board is not the one mapped to this connection"));
            }
        }
        let (token, board) = self.token_and_proven_board(id)?;
        let mut items = vec![];
        let mut cursor = Value::Null;
        for _ in 0..MAX_ITEM_PAGES {
            let data = github::graphql(&token, Q_ITEMS, json!({"id": board.project_id, "cursor": cursor}))?;
            let node = &data["node"];
            if node["id"].as_str() != Some(board.project_id.as_str()) {
                return Err(board_err(404, "BOARD_NOT_FOUND", "The mapped board could not be read"));
            }
            if let Some(nodes) = node["items"]["nodes"].as_array() {
                items.extend(nodes.iter().map(content_title));
            }
            let page = &node["items"]["pageInfo"];
            match (page["hasNextPage"].as_bool(), page["endCursor"].as_str()) {
                (Some(true), Some(next)) => cursor = json!(next),
                _ => return Ok((items, false)),
            }
        }
        Ok((items, true))
    }

    /// One item by its exact id, refused unless it belongs to the
    /// mapped board (the boundary holds even when the token's grant
    /// reaches other boards).
    pub fn board_item(&self, id: &str, item_id: &str) -> Result<Value> {
        if !valid_node_id(item_id, "PVTI_") {
            return Err(bad("item_id must be a GitHub Projects item node id (PVTI_...)"));
        }
        self.mapped_board_row(id)?;
        let (token, board) = self.token_and_proven_board(id)?;
        let data = github::graphql(&token, Q_ITEM, json!({"id": item_id}))?;
        let node = &data["node"];
        if node.is_null() || node["__typename"].as_str() != Some("ProjectV2Item") {
            return Err(board_err(404, "BOARD_ITEM_NOT_FOUND", "No such project item"));
        }
        if node["project"]["id"].as_str() != Some(board.project_id.as_str()) {
            return Err(board_err(403, "BOARD_OUT_OF_BOUNDS", "That item is not on the board mapped to this connection"));
        }
        Ok(content_title(node))
    }

    /// The GitHub Projects boards the connection's account owns, so a
    /// board can be chosen for mapping. Read only; nothing is mapped.
    pub fn connection_boards(&self, id: &str) -> Result<(Vec<Value>, bool)> {
        let row = self.connection(id)?;
        if row.status != "active" {
            return Err(board_err(409, "CONNECTION_NOT_GRANTED", format!("Connection {id} is {}", row.status)));
        }
        let login = row
            .account_login
            .clone()
            .filter(|l| !l.trim().is_empty())
            .ok_or_else(|| board_err(409, "CONNECTION_IDENTITY_UNBOUND", "This connection has no verified account yet; test it first"))?;
        let token = self.github_token(id)?;
        let mut boards = vec![];
        let mut cursor = Value::Null;
        for _ in 0..MAX_BOARD_PAGES {
            let data = github::graphql(&token, Q_OWNER_BOARDS, json!({"login": login, "cursor": cursor}))?;
            let page = &data["repositoryOwner"]["projectsV2"];
            if let Some(nodes) = page["nodes"].as_array() {
                boards.extend(
                    nodes
                        .iter()
                        .filter(|n| n["id"].as_str().is_some_and(|i| valid_node_id(i, "PVT_")))
                        .map(|n| json!({"project_id": n["id"], "number": n["number"], "title": n["title"], "url": n["url"]})),
                );
            }
            match (page["pageInfo"]["hasNextPage"].as_bool(), page["pageInfo"]["endCursor"].as_str()) {
                (Some(true), Some(next)) => cursor = json!(next),
                _ => return Ok((boards, false)),
            }
        }
        Ok((boards, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::mock::{Mock, Req, Resp};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const BOARD: &str = "PVT_mapped";
    const APP_KEY: &str = include_str!("../../tests/fixtures/test_app_key.pem");

    /// One-shot test barrier: the first request reaching `on` reports
    /// it is in flight, then waits to be released.
    struct Gate {
        on: &'static str,
        armed: std::sync::atomic::AtomicBool,
        entered: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Gate {
        fn pass(&self, point: &str) {
            if point == self.on && self.armed.swap(false, Ordering::SeqCst) {
                let _ = self.entered.lock().unwrap().send(());
                let _ = self.release.lock().unwrap().recv_timeout(std::time::Duration::from_secs(20));
            }
        }
    }

    /// (gate, wait-until-in-flight, release)
    fn gate(on: &'static str) -> (Arc<Gate>, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let g = Arc::new(Gate {
            on,
            armed: std::sync::atomic::AtomicBool::new(true),
            entered: std::sync::Mutex::new(entered_tx),
            release: std::sync::Mutex::new(release_rx),
        });
        (g, entered_rx, release_tx)
    }

    fn in_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
        let base = crate::github::TEST_BASE.with(|b| b.borrow().clone());
        std::thread::spawn(move || {
            crate::github::TEST_BASE.with(|b| *b.borrow_mut() = base);
            f()
        })
    }

    #[derive(Clone)]
    struct Knobs {
        gate: Option<Arc<Gate>>,
        /// Answer invalid_grant to this refresh token.
        invalid_grant_for: Option<&'static str>,
        /// Omit `id` from /user (identity evidence absent).
        no_user_id: bool,
        can_update: bool,
        user_id: i64,
        scopes: &'static str,
        /// Omit the X-OAuth-Scopes header (GitHub App user-to-server token).
        no_scope_header: bool,
        /// Mint `ghu_` access tokens (GitHub App user-to-server).
        ghu_token: bool,
        app_perm: &'static str,
        /// When set, every GraphQL call answers with this (status, body).
        gql_override: Option<(u16, Value)>,
        endless_pages: bool,
        /// Refresh answers invalid_grant for any token but `rt-0`.
        single_use_refresh: bool,
        refreshes: Arc<AtomicUsize>,
    }

    fn knobs(can_update: bool) -> Knobs {
        Knobs {
            gate: None,
            invalid_grant_for: None,
            no_user_id: false,
            can_update,
            user_id: 42,
            scopes: "read:user, project",
            no_scope_header: false,
            ghu_token: false,
            app_perm: "write",
            gql_override: None,
            endless_pages: false,
            single_use_refresh: false,
            refreshes: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn mock(k: Knobs) -> Mock {
        Mock::start(move |req: &Req| {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/login/oauth/access_token") => {
                    if let Some(g) = &k.gate {
                        g.pass("token");
                    }
                    if k.invalid_grant_for.is_some_and(|t| body["refresh_token"] == t) {
                        return Resp::json(200, json!({"error": "invalid_grant"}));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    let n = k.refreshes.fetch_add(1, Ordering::SeqCst) + 1;
                    if k.single_use_refresh && (n > 1 || body["refresh_token"] != "rt-0") {
                        return Resp::json(200, json!({"error": "invalid_grant"}));
                    }
                    Resp::json(200, json!({"access_token": format!("{}tok-{n}", if k.ghu_token { "ghu_" } else { "" }), "refresh_token": format!("rt-{n}"), "expires_in": 28800}))
                }
                ("POST", "/app/installations/678/access_tokens") => {
                    let n = k.refreshes.fetch_add(1, Ordering::SeqCst) + 1;
                    Resp::json(201, json!({"token": format!("inst-{n}")}))
                }
                ("GET", "/user") => Resp {
                    status: 200,
                    headers: if k.no_scope_header { vec![] } else { vec![("X-OAuth-Scopes", k.scopes.to_owned())] },
                    body: if k.no_user_id {
                        json!({"login": "Octo"}).to_string()
                    } else {
                        json!({"login": "Octo", "id": k.user_id}).to_string()
                    },
                },
                ("GET", "/app/installations/678") => Resp::json(
                    200,
                    json!({"account": {"login": "octo-org", "id": 42}, "repository_selection": "all",
                           "permissions": {"organization_projects": k.app_perm}}),
                ),
                ("GET", "/installation/repositories") => Resp::json(200, json!({"repositories": []})),
                ("POST", "/graphql") => {
                    if let Some((status, b)) = &k.gql_override {
                        return Resp::json(*status, b.clone());
                    }
                    let q = body["query"].as_str().unwrap_or("");
                    let id = body["variables"]["id"].as_str().unwrap_or("");
                    if q.contains("repositoryOwner") {
                        let page = if body["variables"]["cursor"].is_null() {
                            let mut nodes = vec![json!({"id": BOARD, "number": 7, "title": "Pilot", "url": "https://github.com/orgs/octo/projects/7"})];
                            nodes.extend((0..49).map(|i| json!({"id": format!("PVT_bulk{i}"), "number": 100 + i, "title": format!("Bulk {i}"), "url": ""})));
                            json!({"nodes": nodes, "pageInfo": {"hasNextPage": true, "endCursor": "c1"}})
                        } else {
                            json!({"nodes": [
                                {"id": "PVT_other", "number": 8, "title": "Other", "url": "https://github.com/orgs/octo/projects/8"},
                                {"id": "not-a-board", "number": 9, "title": "Bad", "url": ""}],
                                "pageInfo": {"hasNextPage": false, "endCursor": null}})
                        };
                        return Resp::json(200, json!({"data": {"repositoryOwner": {"projectsV2": page}}}));
                    }
                    if !q.contains("ProjectV2Item{") && !q.contains("first:100") {
                        if let Some(g) = &k.gate {
                            g.pass("graphql");
                        }
                    }
                    let data = if q.contains("ProjectV2Item{") {
                        if id == "PVTI_mine" {
                            json!({"node": {"__typename": "ProjectV2Item", "id": id, "type": "DRAFT_ISSUE", "project": {"id": BOARD}, "content": {"__typename": "DraftIssue", "title": "Draft"}}})
                        } else {
                            json!({"node": {"__typename": "ProjectV2Item", "id": id, "type": "ISSUE", "project": {"id": "PVT_other"}, "content": {"__typename": "Issue", "title": "Elsewhere"}}})
                        }
                    } else if q.contains("first:100") {
                        let second = body["variables"]["cursor"] == "c1";
                        let more = k.endless_pages || !second;
                        let item = if second { "PVTI_second" } else { "PVTI_mine" };
                        json!({"node": {"__typename": "ProjectV2", "id": id, "items": {
                            "pageInfo": {"hasNextPage": more, "endCursor": "c1"},
                            "nodes": [{"id": item, "type": "DRAFT_ISSUE", "content": {"__typename": "DraftIssue", "title": "Draft"}}]}}})
                    } else {
                        json!({"node": {"__typename": "ProjectV2", "id": id, "number": 7, "title": "Pilot", "url": "https://github.com/users/octo/projects/7", "viewerCanUpdate": k.can_update, "owner": {"__typename": "User", "login": "octo"}, "items": {"totalCount": 3}}})
                    };
                    Resp::json(200, json!({"data": data}))
                }
                _ => Resp::json(404, json!({"message": "Not Found"})),
            }
        })
    }

    fn oauth_conn(s: &Db, d: &tempfile::TempDir) -> String {
        let ws = Store::workspace_id_in(&s.db(), &d.path().to_string_lossy()).unwrap();
        let row = s
            .create_connection(
                &json!({"kind":"github","auth_kind":"oauth","workspace_id":ws,"account_login":"octo","account_id":42,"client_id":"cid","scopes":["read:user","project"]}),
                "op",
            )
            .unwrap();
        s.rotate_connection_secret(&row.id, "oauth_refresh_token", "rt-0", "op").unwrap();
        row.id
    }

    fn graphql_calls(m: &Mock) -> usize {
        m.calls().iter().filter(|c| c.path == "/graphql").count()
    }

    #[test]
    fn draft_only_setup_asks_for_no_repository_scope() {
        assert_eq!(oauth_scopes(false, true), vec!["read:user", "project"]);
        assert_eq!(oauth_scopes(true, true), vec!["read:user", "project"]);
        assert!(oauth_scopes(false, false).contains(&"repo".to_owned()));
    }

    #[test]
    fn a_connection_lists_its_account_boards_without_mapping_any() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let m = mock(knobs(true));
        let (boards, truncated) = s.connection_boards(&id).unwrap();
        assert!(!truncated);
        assert_eq!(boards.len(), 51, "every page is read; a malformed board id is dropped");
        assert_eq!(boards[0]["project_id"], BOARD);
        assert_eq!(boards[0]["title"], "Pilot");
        assert_eq!(boards[50]["project_id"], "PVT_other");
        assert_eq!(boards[50]["number"], 8);
        let pages = m.calls().iter().filter(|c| c.body.contains("repositoryOwner")).count();
        assert_eq!(pages, 2, "the second page is requested with the first page's cursor");
        assert!(s.connection_public_json(&id).unwrap()["board"].is_null(), "listing maps nothing");
        assert!(!m.calls().iter().any(|c| c.body.contains("mutation")));
    }

    #[test]
    fn mapping_verifies_by_permission_never_mutates_and_never_leaks_tokens() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let m = mock(knobs(true));
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD, "draft_only": true}), "op").unwrap();
        assert_eq!(board["title"], "Pilot");
        assert_eq!(board["owner"], "octo");
        assert!(board["result_field"].is_null(), "no Result field is chosen at mapping");
        assert_eq!(board["draft_only"], true);
        assert_eq!(board["verification"]["read"], true);
        assert_eq!(board["verification"]["write"], "verified_by_permission");
        assert_eq!(board["verification"]["identity"]["id"], 42);
        assert_eq!(board["verification"]["wider_than_board"], false);
        let row = s.test_connection(&id).unwrap();
        assert!(row.last_verified_at.is_some() && row.last_error.is_none());
        assert!(
            !m.calls().iter().any(|c| c.body.contains("mutation")),
            "verification never mutates the board"
        );
        let public = s.connection_public_json(&id).unwrap().to_string();
        assert!(!public.contains("tok-") && !public.contains("rt-"));
        assert!(public.contains("\"board\""));
    }

    #[test]
    fn valid_cached_token_is_reused_and_an_expired_one_is_renewed() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let k = knobs(true);
        let refreshes = k.refreshes.clone();
        let _m = mock(k);
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        s.test_connection(&id).unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 1, "no forced refresh while the token is valid");
        s.github_tokens.lock().unwrap().insert(id.clone(), ("stale".into(), now_ms() - 1));
        s.test_connection(&id).unwrap();
        assert_eq!(refreshes.load(Ordering::SeqCst), 2, "expired token renewed");
    }

    #[test]
    fn concurrent_checks_share_one_refresh_and_keep_the_connection_active() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.single_use_refresh = true;
        let refreshes = k.refreshes.clone();
        let m = mock(k);
        let base = crate::github::TEST_BASE.with(|b| b.borrow().clone());
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (s, id, base) = (s.clone(), id.clone(), base.clone());
                std::thread::spawn(move || {
                    crate::github::TEST_BASE.with(|b| *b.borrow_mut() = base);
                    s.github_token(&id).map(|_| ())
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(s.connection(&id).unwrap().status, "active");
        drop(m);
    }

    #[test]
    fn dead_refresh_token_revokes_and_clears_the_mapping() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        // Next refresh is rejected by GitHub.
        let mut k = knobs(true);
        k.single_use_refresh = true;
        k.refreshes.store(1, Ordering::SeqCst);
        let _m2 = mock(k);
        s.github_tokens.lock().unwrap().clear();
        let err = s.test_connection(&id).unwrap_err();
        assert_eq!(err.code, "CONNECTION_REVOKED");
        assert_eq!(s.connection(&id).unwrap().status, "revoked");
        assert!(s.connection_board_json(&id).unwrap().is_null());
    }

    #[test]
    fn wrong_account_is_refused_before_touching_the_board() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.user_id = 99;
        let m = mock(k);
        let err = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap_err();
        assert_eq!(err.code, "CONNECTION_ACCOUNT_MISMATCH");
        assert_eq!(graphql_calls(&m), 0);
        assert!(s.connection_board_json(&id).unwrap().is_null());
    }

    #[test]
    fn write_is_not_verified_for_a_read_only_scope_or_a_read_only_account() {
        // Account cannot update the board (viewerCanUpdate=false).
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let m = mock(knobs(false));
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["read"], true);
        assert_eq!(board["verification"]["write"], false);
        assert!(s.test_connection(&id).is_err());
        assert!(s.connection(&id).unwrap().last_error.unwrap().contains("cannot update"));
        drop(m);
        // Token only has read:project although the account could update.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.scopes = "read:user, read:project";
        let m = mock(k);
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], false);
        assert!(s.test_connection(&id).is_err());
        assert!(s.connection(&id).unwrap().last_error.unwrap().contains("no Projects write permission"));
        assert!(!m.calls().iter().any(|c| c.body.contains("mutation")));
    }

    #[test]
    fn user_to_server_token_without_scopes_header_is_governed_by_viewer_can_update() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.no_scope_header = true;
        k.ghu_token = true;
        let _m = mock(k);
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], "verified_by_permission");
        assert!(board["verification"]["basis"].as_str().unwrap().starts_with("viewer_can_update"));
        // Same token shape, account cannot update: not verified.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(false);
        k.no_scope_header = true;
        k.ghu_token = true;
        let _m = mock(k);
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], false);
        // Classic OAuth keeps requiring `project` in the header.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["basis"], "oauth_scope_project+viewer_can_update");
    }

    #[test]
    fn empty_scopes_header_on_a_ghu_token_is_user_to_server_not_read_only() {
        // Observed live (#95): GitHub sends an EMPTY X-OAuth-Scopes header
        // for a GitHub App user-to-server token.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.ghu_token = true;
        k.scopes = "";
        let _m = mock(k);
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], "verified_by_permission");
        assert!(board["verification"]["basis"].as_str().unwrap().contains("user-to-server"));
        // viewerCanUpdate false is read-only regardless of the token shape.
        for (ghu, scopes) in [(true, ""), (false, ""), (false, "read:user, project")] {
            let (s, d) = crate::store::test_store();
            let id = oauth_conn(&s, &d);
            let mut k = knobs(false);
            k.ghu_token = ghu;
            k.scopes = scopes;
            let _m = mock(k);
            let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
            assert_eq!(board["verification"]["write"], false, "ghu={ghu} scopes={scopes:?}");
        }
        // A non-ghu_ token with an empty or missing header stays read-only
        // even when viewerCanUpdate is true.
        for no_header in [false, true] {
            let (s, d) = crate::store::test_store();
            let id = oauth_conn(&s, &d);
            let mut k = knobs(true);
            k.scopes = "";
            k.no_scope_header = no_header;
            let _m = mock(k);
            let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
            assert_eq!(board["verification"]["write"], false, "no_header={no_header}");
        }
        // Classic tokens with scopes keep the scope rule.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.scopes = "read:user, read:project";
        let _m = mock(k);
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], false);
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], "verified_by_permission");
        assert_eq!(board["verification"]["basis"], "oauth_scope_project+viewer_can_update");
    }

    #[test]
    fn refresh_edge_cases_unknown_id_revoked_mid_mint_and_unsaved_rotation() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        // Unknown id: error before any lock is created.
        assert!(s.github_token("conn_missing").is_err());
        // Rotated refresh token cannot be saved: the access token is
        // still cached (connection works), and the failure is returned.
        {
            let db = s.db();
            db.execute_batch("CREATE TRIGGER no_secret_writes BEFORE UPDATE ON connection_secrets BEGIN SELECT RAISE(ABORT,'disk full'); END; CREATE TRIGGER no_secret_inserts BEFORE INSERT ON connection_secrets BEGIN SELECT RAISE(ABORT,'disk full'); END;").unwrap();
        }
        assert!(s.github_token(&id).is_err());
        assert!(s.cached_github_token(&id).is_some(), "fresh access token kept");
        assert_eq!(s.github_token(&id).unwrap().starts_with("tok-"), true);
        // Revoked connection: nothing cached.
        s.revoke_connection(&id, "op").unwrap();
        assert!(s.cached_github_token(&id).is_none());
        assert!(s.github_token(&id).is_err());
    }

    #[test]
    fn mapped_board_boundary_holds_when_the_grant_is_wider() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.scopes = "repo, read:user, project";
        let m = mock(k);
        let board = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["wider_than_board"], true);
        let (items, truncated) = s.board_items(&id, None).unwrap();
        assert_eq!(items.len(), 2, "both pages read");
        assert_eq!(items[0]["id"], "PVTI_mine");
        assert_eq!(items[1]["id"], "PVTI_second");
        assert!(!truncated);
        assert_eq!(s.board_item(&id, "PVTI_mine").unwrap()["title"], "Draft");
        let calls_before = m.calls().len();
        assert_eq!(s.board_items(&id, Some("PVT_other")).unwrap_err().code, "BOARD_OUT_OF_BOUNDS");
        assert_eq!(m.calls().len(), calls_before, "refused before any network call");
        assert_eq!(s.board_item(&id, "PVTI_elsewhere").unwrap_err().code, "BOARD_OUT_OF_BOUNDS");
        assert_eq!(s.board_item(&id, "not-an-item").unwrap_err().code, "BAD_REQUEST");
    }

    #[test]
    fn item_paging_is_bounded_and_reports_truncation() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.endless_pages = true;
        let m = mock(k);
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        let before = graphql_calls(&m);
        let (items, truncated) = s.board_items(&id, None).unwrap();
        assert_eq!(items.len(), MAX_ITEM_PAGES);
        assert!(truncated);
        assert_eq!(graphql_calls(&m) - before, MAX_ITEM_PAGES);
    }

    #[test]
    fn graphql_and_http_failures_become_typed_errors() {
        let cases: Vec<(u16, Value, &str)> = vec![
            (200, json!({"errors": [{"type": "NOT_FOUND", "message": "nope"}]}), "BOARD_NOT_FOUND"),
            (200, json!({"errors": [{"type": "FORBIDDEN", "message": "no"}]}), "BOARD_ACCESS_DENIED"),
            (200, json!({"errors": [{"type": "INSUFFICIENT_SCOPES", "message": "scope"}]}), "BOARD_ACCESS_DENIED"),
            (200, json!({"errors": [{"message": "weird"}]}), "GITHUB_UNAVAILABLE"),
            (401, json!({"message": "Bad credentials"}), "GITHUB_UNAUTHORIZED"),
            (403, json!({"message": "forbidden"}), "GITHUB_UNAVAILABLE"),
            (502, json!({"message": "bad gateway"}), "GITHUB_UNAVAILABLE"),
        ];
        for (status, body, code) in cases {
            let (s, d) = crate::store::test_store();
            let id = oauth_conn(&s, &d);
            let mut k = knobs(true);
            k.gql_override = Some((status, body));
            let _m = mock(k);
            let err = s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap_err();
            assert_eq!(err.code, code, "status {status}");
            assert!(s.connection_board_json(&id).unwrap().is_null(), "nothing mapped on failure");
        }
    }

    #[test]
    fn unmapped_and_malformed_boards_are_rejected_and_revoke_clears_the_mapping() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        assert_eq!(s.board_items(&id, None).unwrap_err().code, "BOARD_NOT_MAPPED");
        assert!(s.map_connection_board(&id, &json!({"project_id": "bad id"}), "op").is_err());
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        s.revoke_connection(&id, "op").unwrap();
        assert!(s.connection_board_json(&id).unwrap().is_null());
    }

    #[test]
    fn github_app_verifies_installation_identity_permission_and_board() {
        let (s, d) = crate::store::test_store();
        let ws = Store::workspace_id_in(&s.db(), &d.path().to_string_lossy()).unwrap();
        let row = s
            .create_connection(
                &json!({"kind":"github","auth_kind":"github_app","workspace_id":ws,"account_login":"octo-org","account_id":42,"app_id":"12345","installation_id":678,"private_key":APP_KEY}),
                "op",
            )
            .unwrap();
        let m = mock(knobs(true));
        let board = s.map_connection_board(&row.id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["identity"]["login"], "octo-org");
        assert_eq!(board["verification"]["write"], "verified_by_permission");
        assert_eq!(board["verification"]["wider_than_board"], true, "repository_selection=all is wider");
        let calls = m.calls();
        let inst = calls.iter().find(|c| c.path == "/app/installations/678").unwrap();
        assert!(inst.auth.starts_with("Bearer ey"), "identity read uses the App JWT");
        assert!(calls.iter().any(|c| c.path == "/installation/repositories" && c.auth.starts_with("Bearer inst-")));
        // Read-only installation permission: write not verified.
        let (s, d) = crate::store::test_store();
        let ws = Store::workspace_id_in(&s.db(), &d.path().to_string_lossy()).unwrap();
        let row = s
            .create_connection(
                &json!({"kind":"github","auth_kind":"github_app","workspace_id":ws,"account_login":"octo-org","account_id":42,"app_id":"12345","installation_id":678,"private_key":APP_KEY}),
                "op",
            )
            .unwrap();
        let mut k = knobs(true);
        k.app_perm = "read";
        let _m = mock(k);
        let board = s.map_connection_board(&row.id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["write"], false);
    }

    fn secret_rows(s: &Db, id: &str) -> i64 {
        s.db()
            .query_row("SELECT COUNT(*) FROM connection_secrets WHERE connection_id=?1", [id], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn revoke_waiting_on_an_in_flight_mint_leaves_no_secret_cache_or_mapping() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("token");
        let mut k = knobs(true);
        k.gate = Some(g);
        let _m = mock(k);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.github_token(&id)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        let t2 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.revoke_connection(&id, "op").map(|_| ())) };
        std::thread::sleep(std::time::Duration::from_millis(150));
        release.send(()).unwrap();
        let _ = t1.join().unwrap();
        t2.join().unwrap().unwrap();
        assert_eq!(secret_rows(&s, &id), 0, "no secret survives the revoke");
        assert!(s.github_tokens.lock().unwrap().get(&id).is_none(), "no cache entry");
        assert_eq!(s.github_token(&id).unwrap_err().code, "CONNECTION_REVOKED");
    }

    #[test]
    fn a_connection_revoked_mid_mint_gets_no_secret_and_no_cache_entry() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("token");
        let mut k = knobs(true);
        k.gate = Some(g);
        let _m = mock(k);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.github_token(&id)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        // Revoked underneath the mint (bypassing the lock on purpose).
        {
            let db = s.db();
            db.execute("UPDATE connections SET status='revoked' WHERE id=?1", [&id]).unwrap();
            db.execute("DELETE FROM connection_secrets WHERE connection_id=?1", [&id]).unwrap();
        }
        release.send(()).unwrap();
        assert_eq!(t1.join().unwrap().unwrap_err().code, "CONNECTION_REVOKED");
        assert_eq!(secret_rows(&s, &id), 0, "no secret stored");
        assert!(s.github_tokens.lock().unwrap().get(&id).is_none(), "no cache entry");
        assert_eq!(s.github_token(&id).unwrap_err().code, "CONNECTION_REVOKED");
    }

    #[test]
    fn a_cached_token_is_not_trusted_for_a_revoked_connection() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        s.github_token(&id).unwrap();
        s.db().execute("UPDATE connections SET status='revoked' WHERE id=?1", [&id]).unwrap();
        assert_eq!(s.github_token(&id).unwrap_err().code, "CONNECTION_REVOKED");
    }

    #[test]
    fn revoke_during_mapping_leaves_no_mapping_row() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("graphql");
        let mut k = knobs(true);
        k.gate = Some(g);
        let _m = mock(k);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.map_connection_board(&id, &json!({"project_id": BOARD}), "op")) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        s.revoke_connection(&id, "op").unwrap();
        release.send(()).unwrap();
        assert!(t1.join().unwrap().is_err());
        let n: i64 = s.db().query_row("SELECT COUNT(*) FROM connection_boards WHERE connection_id=?1", [&id], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn a_stale_verification_cannot_overwrite_a_remapped_boards_verification() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("graphql");
        let mut k = knobs(true);
        k.gate = Some(g.clone());
        g.armed.store(false, Ordering::SeqCst);
        let _m = mock(k);
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        g.armed.store(true, Ordering::SeqCst);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.test_connection(&id).map(|_| ())) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        // Remap to board B while the verification of A is in flight.
        s.map_connection_board(&id, &json!({"project_id": "PVT_board_b"}), "op").unwrap();
        release.send(()).unwrap();
        let _ = t1.join().unwrap();
        let board = s.connection_board_json(&id).unwrap();
        assert_eq!(board["project_id"], "PVT_board_b");
        assert_eq!(board["verification"]["board"]["project_id"], "PVT_board_b", "B's verification untouched");
    }

    #[test]
    fn identity_requires_the_observed_account_id_to_match_the_stored_selection() {
        // Stored id, observed id absent: mismatch.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let mut k = knobs(true);
        k.no_user_id = true;
        let m = mock(k);
        assert_eq!(s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap_err().code, "CONNECTION_ACCOUNT_MISMATCH");
        assert_eq!(graphql_calls(&m), 0);
        drop(m);
        // Stored login differs from the observed login: mismatch.
        let (s, d) = crate::store::test_store();
        let ws = Store::workspace_id_in(&s.db(), &d.path().to_string_lossy()).unwrap();
        let row = s.create_connection(&json!({"kind":"github","auth_kind":"github_app","workspace_id":ws,"account_login":"someone-else","app_id":"12345","installation_id":678,"private_key":APP_KEY}), "op").unwrap();
        let _m = mock(knobs(true));
        assert_eq!(s.map_connection_board(&row.id, &json!({"project_id": BOARD}), "op").unwrap_err().code, "CONNECTION_ACCOUNT_MISMATCH");
    }

    #[test]
    fn a_connection_with_no_stored_identity_binds_the_observed_account_at_mapping() {
        let (s, d) = crate::store::test_store();
        let ws = Store::workspace_id_in(&s.db(), &d.path().to_string_lossy()).unwrap();
        let row = s.create_connection(&json!({"kind":"github","auth_kind":"github_app","workspace_id":ws,"app_id":"12345","installation_id":678,"private_key":APP_KEY}), "op").unwrap();
        assert!(row.account_id.is_none() && row.account_login.is_none());
        let _m = mock(knobs(true));
        let board = s.map_connection_board(&row.id, &json!({"project_id": BOARD}), "op").unwrap();
        assert_eq!(board["verification"]["identity"]["basis"], "bound_at_mapping");
        let bound = s.connection(&row.id).unwrap();
        assert_eq!(bound.account_id, Some(42));
        assert_eq!(bound.account_login.as_deref(), Some("octo-org"));
        // From now on the stored id is the proof.
        s.test_connection(&row.id).unwrap();
        assert_eq!(s.connection_board_json(&row.id).unwrap()["verification"]["identity"]["basis"], "account_id_match");
        // A verification (not a mapping) never binds: unbound is refused.
        s.db().execute("UPDATE connections SET account_id=NULL WHERE id=?1", [&row.id]).unwrap();
        assert!(s.test_connection(&row.id).is_err());
        assert!(s.connection(&row.id).unwrap().last_error.unwrap().contains("no stored account id"));
    }

    #[test]
    fn rotating_auth_secret_during_a_mint_discards_the_old_mint_and_uses_the_new_credential() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("token");
        let mut k = knobs(true);
        k.gate = Some(g);
        let m = mock(k);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.github_token(&id)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        let t2 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-new", "op")) };
        std::thread::sleep(std::time::Duration::from_millis(150));
        release.send(()).unwrap();
        assert_eq!(t1.join().unwrap().unwrap_err().code, "CONNECTION_CREDENTIAL_CHANGED");
        t2.join().unwrap().unwrap();
        assert!(s.github_tokens.lock().unwrap().get(&id).is_none(), "old mint not cached");
        // The old mint's rotated refresh token (rt-1) was not published:
        // the next mint presents the operator's new credential.
        s.github_token(&id).unwrap();
        let bodies: Vec<String> = m.calls().iter().filter(|c| c.path == "/login/oauth/access_token").map(|c| c.body.clone()).collect();
        assert!(bodies.last().unwrap().contains("rt-new"), "{bodies:?}");
    }

    #[test]
    fn rotating_an_auth_secret_refuses_board_reads_until_reverify_with_strict_identity() {
        // Same account: refused until re-verify, then works.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        s.board_items(&id, None).unwrap();
        s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-new", "op").unwrap();
        assert_eq!(s.board_items(&id, None).unwrap_err().code, "BOARD_REVERIFY_REQUIRED");
        assert_eq!(s.board_item(&id, "PVTI_mine").unwrap_err().code, "BOARD_REVERIFY_REQUIRED");
        assert_eq!(s.connection_board_json(&id).unwrap()["reverify_required"], true);
        s.test_connection(&id).unwrap();
        assert_eq!(s.connection_board_json(&id).unwrap()["reverify_required"], false);
        s.board_items(&id, None).unwrap();
        s.board_item(&id, "PVTI_mine").unwrap();
        // Different account behind the new credential: stays refused.
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-other", "op").unwrap();
        let mut k = knobs(true);
        k.user_id = 99;
        let _m2 = mock(k);
        let err = s.test_connection(&id).unwrap_err();
        assert_eq!(err.code, "CONNECTION_ACCOUNT_MISMATCH");
        assert_eq!(s.board_items(&id, None).unwrap_err().code, "BOARD_REVERIFY_REQUIRED");
        assert_eq!(s.board_item(&id, "PVTI_mine").unwrap_err().code, "BOARD_REVERIFY_REQUIRED");
    }

    #[test]
    fn rotating_the_webhook_secret_keeps_the_mapping_usable() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let _m = mock(knobs(true));
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        s.rotate_connection_secret(&id, "webhook_secret", "whsec-new", "op").unwrap();
        assert_eq!(s.connection_board_json(&id).unwrap()["reverify_required"], false);
        s.board_items(&id, None).unwrap();
    }

    fn mapped_with_gate(s: &Db, id: &str) -> (Arc<Gate>, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>, Mock) {
        let (g, entered, release) = gate("graphql");
        g.armed.store(false, Ordering::SeqCst);
        let mut k = knobs(true);
        k.gate = Some(g.clone());
        let m = mock(k);
        s.map_connection_board(id, &json!({"project_id": BOARD}), "op").unwrap();
        g.armed.store(true, Ordering::SeqCst);
        (g, entered, release, m)
    }

    #[test]
    fn rotation_during_a_paused_verify_keeps_reverify_set_until_a_strict_reverify() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (_g, entered, release, _m) = mapped_with_gate(&s, &id);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.test_connection(&id).map(|_| ())) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-new", "op").unwrap();
        release.send(()).unwrap();
        assert_eq!(t1.join().unwrap().unwrap_err().code, "CONNECTION_CREDENTIAL_CHANGED");
        assert_eq!(s.connection_board_json(&id).unwrap()["reverify_required"], true, "old proof did not clear it");
        assert_eq!(s.board_items(&id, None).unwrap_err().code, "BOARD_REVERIFY_REQUIRED");
        s.test_connection(&id).unwrap();
        assert_eq!(s.connection_board_json(&id).unwrap()["reverify_required"], false);
        s.board_items(&id, None).unwrap();
    }

    #[test]
    fn rotation_during_a_paused_map_or_remap_rejects_the_old_proof() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("graphql");
        let mut k = knobs(true);
        k.gate = Some(g.clone());
        let _m = mock(k);
        // First map: nothing is created.
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.map_connection_board(&id, &json!({"project_id": BOARD}), "op")) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-new", "op").unwrap();
        release.send(()).unwrap();
        assert_eq!(t1.join().unwrap().unwrap_err().code, "CONNECTION_CREDENTIAL_CHANGED");
        assert_eq!(s.board_items(&id, None).unwrap_err().code, "BOARD_NOT_MAPPED");
        // A proper map under the new credential, then a paused remap.
        g.armed.store(false, Ordering::SeqCst);
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        s.board_items(&id, None).unwrap();
        g.armed.store(true, Ordering::SeqCst);
        let t2 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.map_connection_board(&id, &json!({"project_id": "PVT_board_b"}), "op")) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-newer", "op").unwrap();
        release.send(()).unwrap();
        assert_eq!(t2.join().unwrap().unwrap_err().code, "CONNECTION_CREDENTIAL_CHANGED");
        let board = s.connection_board_json(&id).unwrap();
        assert_eq!(board["project_id"], BOARD, "the stale remap changed nothing");
        assert_eq!(board["reverify_required"], true);
        assert_eq!(s.board_items(&id, None).unwrap_err().code, "BOARD_REVERIFY_REQUIRED");
    }

    #[test]
    fn rotation_between_token_fetch_and_board_read_denies_the_read() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let m = mock(knobs(true));
        s.map_connection_board(&id, &json!({"project_id": BOARD}), "op").unwrap();
        for item in [false, true] {
            let before = graphql_calls(&m);
            let (s2, id2) = (s.clone(), id.clone());
            super::TEST_AFTER_TOKEN.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    s2.rotate_connection_secret(&id2, "oauth_refresh_token", "rt-x", "op").unwrap();
                }))
            });
            let err = if item {
                s.board_item(&id, "PVTI_mine").unwrap_err()
            } else {
                s.board_items(&id, None).unwrap_err()
            };
            assert_eq!(err.code, "BOARD_REVERIFY_REQUIRED");
            assert_eq!(graphql_calls(&m), before, "no board read was made");
            s.test_connection(&id).unwrap();
        }
    }

    #[test]
    fn a_supplanted_mint_getting_invalid_grant_does_not_revoke_the_rotated_credential() {
        let (s, d) = crate::store::test_store();
        let id = oauth_conn(&s, &d);
        let (g, entered, release) = gate("token");
        let mut k = knobs(true);
        k.gate = Some(g);
        k.invalid_grant_for = Some("rt-0");
        let _m = mock(k);
        let t1 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.github_token(&id)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        let t2 = { let (s, id) = (s.clone(), id.clone()); in_thread(move || s.rotate_connection_secret(&id, "oauth_refresh_token", "rt-new", "op")) };
        std::thread::sleep(std::time::Duration::from_millis(150));
        release.send(()).unwrap();
        assert_eq!(t1.join().unwrap().unwrap_err().code, "CONNECTION_CREDENTIAL_CHANGED");
        t2.join().unwrap().unwrap();
        assert_eq!(s.connection(&id).unwrap().status, "active");
        assert_eq!(secret_rows(&s, &id), 1, "the new credential survives");
        assert!(s.github_token(&id).unwrap().starts_with("tok-"));
    }
}
