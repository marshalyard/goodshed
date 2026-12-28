//! Deleting: what someone asks for, and what nothing uses any more.
//!
//! Someone deletes tags, images and files from a repository. The bytes go later, in a cleaning, when no
//! image of the tenant uses them and nobody has uploaded them or asked for them for a while. A push
//! uploads files before the image that uses them, so cleaning must not take them away in between.
//!
//! The lock on a tenant's database is also the lock on which of its files are there. So a file is never
//! deleted while someone else adds it.

use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rusqlite::{params, Connection, OptionalExtension};

use crate::name::{Digest, Reference, Repository};
use crate::space::{cost, COST};
use crate::store::{lock, now, text, Store};

#[derive(Debug, PartialEq, Eq)]
pub enum Deleted {
    Done,
    Unknown,
    /// An image needs it, and would break.
    Used,
}

/// What a cleaning deleted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub files: u64,
    pub bytes: u64,
    pub uploads: u64,
}

/// Files that are not an image and that none uses, since the time `?1`.
const UNUSED: &str = "seen <= ?1 \
    AND NOT EXISTS (SELECT 1 FROM images WHERE images.digest = files.digest) \
    AND NOT EXISTS (SELECT 1 FROM uses WHERE uses.digest = files.digest)";

impl Store {
    /// Deletes a tag, or an image with all its tags.
    pub fn delete_image(
        &self,
        repository: &Repository,
        reference: &Reference,
    ) -> Result<Deleted, String> {
        let digest = match reference {
            Reference::Digest(digest) => digest.to_string(),
            Reference::Tag(tag) => {
                return self.delete(repository, |db| {
                    let tags = "DELETE FROM tags WHERE repository = ? AND tag = ?";
                    let count = db.execute(tags, [repository.name(), tag.as_str()])?;
                    Ok(if count == 0 {
                        Deleted::Unknown
                    } else {
                        Deleted::Done
                    })
                });
            }
        };
        self.delete(repository, |db| {
            let what = [repository.name(), &digest];
            if !exists(db, "images", what)? {
                return Ok(Deleted::Unknown);
            }
            if exists(db, "uses", what)? {
                return Ok(Deleted::Used);
            }
            // Nothing may use its files now, so they stay for a while from here on.
            db.execute(
                "UPDATE files SET seen = ?3 WHERE digest = ?2 OR digest IN \
                 (SELECT digest FROM uses WHERE repository = ?1 AND image = ?2)",
                params![what[0], what[1], now()],
            )?;
            for delete in [
                "DELETE FROM tags WHERE repository = ? AND digest = ?",
                "DELETE FROM uses WHERE repository = ? AND image = ?",
                "DELETE FROM referrers WHERE repository = ? AND digest = ?",
                "DELETE FROM images WHERE repository = ? AND digest = ?",
            ] {
                db.execute(delete, what)?;
            }
            Ok(Deleted::Done)
        })
    }

    /// Takes a file from a repository.
    pub fn delete_file(&self, repository: &Repository, file: &Digest) -> Result<Deleted, String> {
        self.delete(repository, |db| {
            let what = [repository.name(), &file.to_string()];
            if !exists(db, "held", what)? {
                return Ok(Deleted::Unknown);
            }
            if exists(db, "uses", what)? {
                return Ok(Deleted::Used);
            }
            db.execute("DELETE FROM held WHERE repository = ? AND digest = ?", what)?;
            Ok(Deleted::Done)
        })
    }

    fn delete(
        &self,
        repository: &Repository,
        change: impl FnOnce(&Connection) -> rusqlite::Result<Deleted>,
    ) -> Result<Deleted, String> {
        let Some(db) = self.tenant(repository.tenant(), false)? else {
            return Ok(Deleted::Unknown);
        };
        let mut db = lock(&db);
        let all = db.transaction().map_err(text)?;
        let deleted = change(&all).map_err(text)?;
        all.commit().map_err(text)?;
        Ok(deleted)
    }

    /// The tenants that have something.
    pub fn all_tenants(&self) -> Result<Vec<String>, String> {
        let folder = self.tenants();
        let names = names(folder).map_err(|problem| format!("{}: {problem}", folder.display()))?;
        Ok(names)
    }

    /// Deletes what `tenant` has not used for as long as `keep`: files, and uploads that nobody went on
    /// with.
    pub fn clean(&self, tenant: &str, keep: Duration) -> Result<Cleaned, String> {
        let mut cleaned = Cleaned::default();
        let folder = self.tenants().join(tenant);
        let wrong = |problem: io::Error| format!("{}: {problem}", folder.display());
        // First, as what is deleted later has to be among what was counted.
        let space = self.space(tenant)?;
        let uploads = folder.join("uploads");
        for name in names(&uploads).map_err(wrong)? {
            let old = SystemTime::now().checked_sub(keep);
            let old = old.unwrap_or(SystemTime::UNIX_EPOCH);
            let discarded = self.uploads.discard_older(&uploads.join(name), old);
            if let Some(size) = discarded.map_err(wrong)? {
                space.give_back(cost(size));
                cleaned.uploads += 1;
            }
        }
        // Without its database, nothing says what a tenant has. That is not a reason to delete all of it.
        let Some(db) = self.tenant(tenant, false)? else {
            return Ok(cleaned);
        };
        let keep = i64::try_from(keep.as_secs()).unwrap_or(i64::MAX);
        let since = now().saturating_sub(keep);
        {
            let mut db = lock(&db);
            let change = db.transaction().map_err(text)?;
            let sum = format!("SELECT coalesce(sum({COST}), 0) FROM files WHERE {UNUSED}");
            let sum = change.query_row(&sum, [since], |row| row.get(0));
            let sum = sum.map_err(text)?;
            let held = format!(
                "DELETE FROM held WHERE digest IN (SELECT digest FROM files WHERE {UNUSED})"
            );
            change
                .execute(&held, [since])
                .and_then(|_| change.execute(&format!("DELETE FROM files WHERE {UNUSED}"), [since]))
                .and_then(|_| change.commit())
                .map_err(text)?;
            space.give_back(sum);
        }
        // Then all that no longer is in the list. A crash can have left such files, too.
        for algorithm in ["sha256", "sha512"] {
            let folder = folder.join("files").join(algorithm);
            for part in names(&folder).map_err(wrong)? {
                let folder = folder.join(part);
                let names = names(&folder).map_err(wrong)?;
                // Others get their turn after each folder.
                let db = lock(&db);
                let known = "SELECT 1 FROM files WHERE digest = ?";
                let mut known = db.prepare_cached(known).map_err(text)?;
                for name in names {
                    let digest = format!("{algorithm}:{name}");
                    if digest.parse::<Digest>().is_err() || known.exists([digest]).map_err(text)? {
                        continue;
                    }
                    let path = folder.join(name);
                    let size = fs::metadata(&path).map_err(wrong)?.len();
                    fs::remove_file(&path).map_err(wrong)?;
                    cleaned.files += 1;
                    cleaned.bytes += size;
                }
            }
        }
        Ok(cleaned)
    }
}

fn exists(db: &Connection, table: &str, what: [&str; 2]) -> rusqlite::Result<bool> {
    let query = format!("SELECT 1 FROM {table} WHERE repository = ? AND digest = ? LIMIT 1");
    let mut query = db.prepare_cached(&query)?;
    Ok(query.query_row(what, |_| Ok(())).optional()?.is_some())
}

/// What is in a folder. Nothing, if it is not there.
pub(crate) fn names(folder: &Path) -> io::Result<Vec<String>> {
    let all = match fs::read_dir(folder) {
        Err(problem)
            if matches!(
                problem.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new())
        }
        all => all?,
    };
    // Names that are not text are not ours.
    all.map(|one| Ok(one?.file_name().into_string().ok()))
        .filter_map(Result::transpose)
        .collect()
}
