//! What is kept on disk: a folder for each tenant, with its files and a database that lists them.
//!
//! ```text
//! goodshed.lock
//! tenants/shop/goodshed.db
//! tenants/shop/files/sha256/4b/4b1d…
//! tenants/shop/uploads/7
//! ```
//!
//! A file is complete under its name before the database lists it. So a crash can leave a file that
//! nobody lists, and never the opposite.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};

use crate::name::{Algorithm, Digest, Reference, Repository, Tag};

/// The version of the tables below.
const VERSION: i64 = 1;
const TABLES: &str = "
    -- Every file once, however many repositories have it.
    CREATE TABLE files (
        digest TEXT PRIMARY KEY,
        size INTEGER NOT NULL
    ) STRICT, WITHOUT ROWID;
    -- Which files can be asked for in a repository.
    CREATE TABLE held (
        repository TEXT NOT NULL,
        digest TEXT NOT NULL REFERENCES files,
        PRIMARY KEY (repository, digest)
    ) STRICT, WITHOUT ROWID;
    -- An image is a file too: the document that lists its other files.
    CREATE TABLE images (
        repository TEXT NOT NULL,
        digest TEXT NOT NULL REFERENCES files,
        media_type TEXT NOT NULL,
        PRIMARY KEY (repository, digest)
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE tags (
        repository TEXT NOT NULL,
        tag TEXT NOT NULL,
        digest TEXT NOT NULL,
        PRIMARY KEY (repository, tag),
        FOREIGN KEY (repository, digest) REFERENCES images
    ) STRICT, WITHOUT ROWID;
";
/// Databases kept open. Each takes a few file descriptors.
const OPEN: usize = 64;

type Database = Arc<Mutex<Connection>>;

pub struct Store {
    tenants: PathBuf,
    open: Mutex<HashMap<String, Database>>,
    /// Names the next file that is being written.
    next: AtomicU64,
    /// Held for as long as this is there.
    _lock: File,
}

/// Something to send, open for reading.
#[derive(Debug)]
pub struct Found {
    pub digest: Digest,
    pub size: u64,
    pub file: File,
}

impl Store {
    /// Opens what is in `folder`, which is made if there is none. No other process can use it until this
    /// one ends.
    pub fn open(folder: &Path) -> Result<Self, String> {
        let wrong = |problem: io::Error| format!("{}: {problem}", folder.display());
        let tenants = folder.join("tenants");
        make_folder(&tenants).map_err(wrong)?;
        let lock = File::create(folder.join("goodshed.lock")).map_err(wrong)?;
        lock.try_lock()
            .map_err(|_| format!("{}: another goodshed is using it", folder.display()))?;
        Ok(Self {
            tenants,
            open: Mutex::default(),
            next: AtomicU64::new(0),
            _lock: lock,
        })
    }

    /// The folder with one for each tenant.
    pub fn tenants(&self) -> &Path {
        &self.tenants
    }

    /// One of the files that a repository has. Images are not among them.
    pub fn file(&self, repository: &Repository, digest: &Digest) -> Result<Option<Found>, String> {
        let Some(db) = self.tenant(repository, false)? else {
            return Ok(None);
        };
        let size = lock(&db)
            .prepare_cached(
                "SELECT size FROM held JOIN files USING (digest) WHERE repository = ? AND digest = ?",
            )
            .and_then(|mut one| {
                let what = params![repository.name(), digest.to_string()];
                one.query_row(what, |row| row.get(0)).optional()
            })
            .map_err(text)?;
        size.map(|size| self.found(repository, digest.clone(), size))
            .transpose()
    }

    /// An image and its media type.
    pub fn image(
        &self,
        repository: &Repository,
        reference: &Reference,
    ) -> Result<Option<(Found, String)>, String> {
        let Some(db) = self.tenant(repository, false)? else {
            return Ok(None);
        };
        let (which, value) = match reference {
            Reference::Digest(digest) => ("digest = ?2", digest.to_string()),
            Reference::Tag(tag) => (
                "digest = (SELECT digest FROM tags WHERE repository = ?1 AND tag = ?2)",
                tag.as_str().into(),
            ),
        };
        let query = format!(
            "SELECT digest, size, media_type FROM images JOIN files USING (digest) \
             WHERE repository = ?1 AND {which}"
        );
        let row = lock(&db)
            .prepare_cached(&query)
            .and_then(|mut one| {
                one.query_row(params![repository.name(), value], |row| {
                    Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()
            })
            .map_err(text)?;
        let Some((digest, size, media_type)) = row else {
            return Ok(None);
        };
        let found = self.found(repository, digest.parse()?, size)?;
        Ok(Some((found, media_type)))
    }

    /// Up to `count` tags after `last`, in the order of their bytes. `None` if there is no such
    /// repository.
    pub fn tags(
        &self,
        repository: &Repository,
        count: usize,
        last: &str,
    ) -> Result<Option<Vec<String>>, String> {
        let Some(db) = self.tenant(repository, false)? else {
            return Ok(None);
        };
        let db = lock(&db);
        let name = repository.name();
        let known = "SELECT EXISTS (SELECT 1 FROM images WHERE repository = ?1) \
                     OR EXISTS (SELECT 1 FROM held WHERE repository = ?1)";
        let known: bool = db
            .query_row(known, [name], |row| row.get(0))
            .map_err(text)?;
        if !known {
            return Ok(None);
        }
        let tags = "SELECT tag FROM tags WHERE repository = ? AND tag > ? ORDER BY tag LIMIT ?";
        let tags = db.prepare_cached(tags).and_then(|mut all| {
            let count = i64::try_from(count).unwrap_or(i64::MAX);
            let rows = all.query_map(params![name, last, count], |row| row.get(0))?;
            rows.collect()
        });
        tags.map(Some).map_err(text)
    }

    /// Adds a file to a repository, which is made if there is none.
    pub fn put_file(&self, repository: &Repository, content: &[u8]) -> Result<Digest, String> {
        self.put_file_as(Algorithm::Sha256, repository, content)
    }

    pub fn put_file_as(
        &self,
        algorithm: Algorithm,
        repository: &Repository,
        content: &[u8],
    ) -> Result<Digest, String> {
        let digest = Digest::of(algorithm, content);
        self.put(repository, &digest, content, |change| {
            let held = "INSERT OR IGNORE INTO held VALUES (?, ?)";
            change.execute(held, params![repository.name(), digest.to_string()])
        })?;
        Ok(digest)
    }

    /// Adds an image to a repository, and points `tag` at it.
    pub fn put_image(
        &self,
        repository: &Repository,
        media_type: &str,
        content: &[u8],
        tag: Option<&Tag>,
    ) -> Result<Digest, String> {
        let digest = Digest::of(Algorithm::Sha256, content);
        self.put(repository, &digest, content, |change| {
            let (name, digest) = (repository.name(), digest.to_string());
            let image = "INSERT OR REPLACE INTO images VALUES (?, ?, ?)";
            change.execute(image, params![name, digest, media_type])?;
            let Some(tag) = tag else { return Ok(0) };
            let tagged = "INSERT OR REPLACE INTO tags VALUES (?, ?, ?)";
            change.execute(tagged, params![name, tag.as_str(), digest])
        })?;
        Ok(digest)
    }

    fn put(
        &self,
        repository: &Repository,
        digest: &Digest,
        content: &[u8],
        list: impl FnOnce(&Connection) -> rusqlite::Result<usize>,
    ) -> Result<(), String> {
        let db = self.tenant(repository, true)?;
        let db = db.expect("made if there is none");
        let path = self.path(repository, digest);
        let folder = path.parent().expect("a file is in a folder");
        let uploads = self.tenants.join(repository.tenant()).join("uploads");
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let unfinished = uploads.join(number.to_string());
        make_folder(folder)
            .and_then(|()| make_folder(&uploads))
            .and_then(|()| write(&unfinished, content))
            .and_then(|()| fs::rename(&unfinished, &path))
            .and_then(|()| File::open(folder)?.sync_all())
            .map_err(|problem| format!("{}: {problem}", path.display()))?;
        let mut db = lock(&db);
        let change = db.transaction().map_err(text)?;
        let file = "INSERT OR IGNORE INTO files VALUES (?, ?)";
        change
            .execute(file, params![digest.to_string(), content.len()])
            .and_then(|_| list(&change))
            .and_then(|_| change.commit())
            .map_err(text)
    }

    fn found(&self, repository: &Repository, digest: Digest, size: u64) -> Result<Found, String> {
        let path = self.path(repository, &digest);
        let wrong = |problem: String| format!("{}: {problem}", path.display());
        let file = File::open(&path).map_err(|problem| wrong(problem.to_string()))?;
        let there = file
            .metadata()
            .map_err(|problem| wrong(problem.to_string()))?;
        if there.len() != size {
            let problem = format!("it has {} bytes and should have {size}", there.len());
            return Err(wrong(problem));
        }
        Ok(Found { digest, size, file })
    }

    fn path(&self, repository: &Repository, digest: &Digest) -> PathBuf {
        let hex = digest.hex();
        self.tenants
            .join(repository.tenant())
            .join("files")
            .join(digest.algorithm().as_str())
            .join(&hex[..2])
            .join(hex)
    }

    /// The database of the repository's tenant. `None` if there is none and it is not to be made.
    fn tenant(&self, repository: &Repository, make: bool) -> Result<Option<Database>, String> {
        let tenant = repository.tenant();
        let folder = self.tenants.join(tenant);
        let path = folder.join("goodshed.db");
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(db) = open.get(tenant) {
            return Ok(Some(db.clone()));
        }
        if !path.exists() {
            if !make {
                return Ok(None);
            }
            make_folder(&folder).map_err(|problem| format!("{}: {problem}", folder.display()))?;
        }
        if open.len() >= OPEN {
            let idle = |db: &Database| Arc::strong_count(db) == 1;
            let idle = open.iter().find(|(_, db)| idle(db));
            if let Some(name) = idle.map(|(name, _)| name.clone()) {
                open.remove(&name);
            }
        }
        let db = prepare(&path).map_err(|problem| format!("{}: {problem}", path.display()))?;
        let db = Arc::new(Mutex::new(db));
        open.insert(tenant.into(), db.clone());
        Ok(Some(db))
    }
}

fn prepare(path: &Path) -> rusqlite::Result<Connection> {
    let mut db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    // A push that was answered survives a power cut.
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "foreign_keys", true)?;
    let start = db.transaction()?;
    let version: i64 = start.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version > VERSION {
        let problem = "it was written by a newer version".into();
        return Err(rusqlite::Error::ToSqlConversionFailure(problem));
    }
    if version < 1 {
        start.execute_batch(TABLES)?;
        start.pragma_update(None, "user_version", VERSION)?;
    }
    start.commit()?;
    Ok(db)
}

fn write(path: &Path, content: &[u8]) -> io::Result<()> {
    // One that a crash left is overwritten.
    let mut file = File::create(path)?;
    file.write_all(content)?;
    file.sync_all()
}

/// Makes a folder and those that it is in, so that they are still there after a power cut.
fn make_folder(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let parent = path.parent().filter(|parent| *parent != Path::new(""));
    let parent = parent.unwrap_or(Path::new("."));
    make_folder(parent)?;
    match fs::create_dir(path) {
        // Someone else was faster.
        Err(problem) if problem.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(problem) => Err(problem),
        Ok(()) => File::open(parent)?.sync_all(),
    }
}

fn lock(db: &Database) -> MutexGuard<'_, Connection> {
    // A panic rolls back what it was in.
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(problem: rusqlite::Error) -> String {
    format!("the database: {problem}")
}
