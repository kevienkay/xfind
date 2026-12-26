//! Changes are ranked, not ordered by commit. Until the last page is
//! acknowledged we must remember individual file versions, not just a clock.
use super::{Library, Result, Rule, SearchPage};
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;
use std::path::Path;

const STALE: &str = "Page expired or incomplete. Run changes again and use its review_token";

fn version(path: &Path, generation: u64) -> [u8; 32] {
    // Keep matched paths out of the settings database. Each replacement
    // receives a new generation, even when the path stays the same.
    let mut hash = blake3::Hasher::new();
    hash.update(&generation.to_le_bytes());
    hash.update(path.as_os_str().as_encoded_bytes());
    *hash.finalize().as_bytes()
}

impl Library {
    pub fn changes_filtered(
        &self,
        rule: &Rule,
        limit: usize,
        accept: impl Fn(&Path) -> bool,
    ) -> Result<SearchPage> {
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        let (criteria, reviewed): (String, u64) = tx.query_row(
            "SELECT criteria, reviewed FROM rules WHERE id = ?1",
            [rule.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if reviewed != rule.reviewed
            || serde_json::from_str::<super::Criteria>(&criteria)? != rule.criteria
        {
            return Err(STALE.into());
        }
        let seen = tx
            .prepare("SELECT version FROM reviewed_versions WHERE rule_id = ?1")?
            .query_map([rule.id], |row| row.get::<_, [u8; 32]>(0))?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut page = self.search_records(
            &rule.criteria,
            Some(reviewed),
            true,
            limit.clamp(1, 1_000),
            |row| !seen.contains(&version(&row.path, row.generation)) && accept(&row.path),
        )?;
        if page.hits.is_empty() {
            tx.execute("DELETE FROM review_pages WHERE rule_id = ?1", [rule.id])?;
            tx.commit()?;
            return Ok(page);
        }
        // A generation alone cannot identify two different pages of the
        // same commit. Keep the legacy numeric command for unambiguous pages.
        let mut versions: Vec<_> = page
            .hits
            .iter()
            .map(|hit| version(&hit.path, hit.generation))
            .collect();
        // Retrying a broken document can create an unrelated commit. Keep
        // the original acknowledgement boundary for an unchanged set.
        versions.sort_unstable();
        let versions = versions.as_flattened();
        let previous = tx
            .query_row(
                "SELECT id, generation, versions = ?2 AND more = ?3
                 FROM review_pages WHERE rule_id = ?1",
                params![rule.id, versions, page.more],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, bool>(2)?,
                    ))
                },
            )
            .optional()?;
        let id = match previous {
            Some((id, generation, true)) => {
                page.generation = generation;
                id
            }
            _ => {
                let ambiguous = previous.is_some_and(|(_, prior, _)| prior == page.generation);
                let require_token = page.more || ambiguous || !seen.is_empty();
                tx.execute(
                    "INSERT OR REPLACE INTO review_pages
                     (rule_id, generation, versions, more, require_token) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![rule.id, page.generation, versions, page.more, require_token],
                )?;
                tx.last_insert_rowid()
            }
        };
        page.review_token = Some(format!("p{id}"));
        tx.commit()?;
        Ok(page)
    }

    pub fn review(&self, rule_id: i64, token: &str) -> Result<()> {
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        let (id, generation, versions, more, require_token): (i64, u64, Vec<u8>, bool, bool) = tx
            .query_row(
                "SELECT id, generation, versions, more, require_token FROM review_pages WHERE rule_id = ?1",
                [rule_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            ).optional()?.ok_or(STALE)?;
        if versions.is_empty()
            || (token != format!("p{id}") && (require_token || token != generation.to_string()))
        {
            return Err(STALE.into());
        }
        if more {
            let mut insert = tx.prepare(
                "INSERT OR IGNORE INTO reviewed_versions (rule_id, version) VALUES (?1, ?2)",
            )?;
            for digest in versions.chunks_exact(32) {
                insert.execute(params![rule_id, digest])?;
            }
        } else {
            // This is the generation captured before the page's reader was
            // opened. Files committed afterwards remain pending.
            tx.execute(
                "UPDATE rules SET reviewed = max(reviewed, ?2) WHERE id = ?1",
                params![rule_id, generation],
            )?;
            tx.execute(
                "DELETE FROM reviewed_versions WHERE rule_id = ?1",
                [rule_id],
            )?;
        }
        tx.execute("DELETE FROM review_pages WHERE rule_id = ?1", [rule_id])?;
        tx.commit()?;
        Ok(())
    }
}
