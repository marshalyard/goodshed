//! What is kept on disk: a folder for each tenant, with its files and a database that lists them.
//!
//! ```text
//! goodshed.lock
//! tenants/shop/goodshed.db
//! tenants/shop/files/sha256/4b/4b1d…
//! tenants/shop/uploads/5e8f….resize
//! ```
//!
//! A file is complete under its name before the database lists it. So a crash can leave a file that
//! nobody lists, and never the opposite.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use telegraph::deletion::Deletions;
use telegraph::warn;

use crate::clean::names;
use crate::image::Image;
use crate::name::{Algorithm, Digest, Reference, Repository, Tag};
use crate::space::{cost, Limits, Share, Space, COST};
use crate::upload::{Trouble, Upload, Uploads};

/// The version of the tables below.
const VERSION: i64 = 2;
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
    -- What an image cannot be used without. It is not deleted.
    CREATE TABLE uses (
        repository TEXT NOT NULL,
        image TEXT NOT NULL,
        digest TEXT NOT NULL REFERENCES files,
        PRIMARY KEY (repository, image, digest),
        FOREIGN KEY (repository, image) REFERENCES images
    ) STRICT, WITHOUT ROWID;
    -- Images that say something about another one, their subject, which may not be there.
    CREATE TABLE referrers (
        repository TEXT NOT NULL,
        subject TEXT NOT NULL,
        digest TEXT NOT NULL,
        kind TEXT,
        descriptor TEXT NOT NULL,
        PRIMARY KEY (repository, subject, digest),
        FOREIGN KEY (repository, digest) REFERENCES images
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE tags (
        repository TEXT NOT NULL,
        tag TEXT NOT NULL,
        digest TEXT NOT NULL,
        PRIMARY KEY (repository, tag),
        FOREIGN KEY (repository, digest) REFERENCES images
    ) STRICT, WITHOUT ROWID;
";
/// Added for deleting.
const TABLES_2: &str = "
    -- When a file was last uploaded or asked for, or lost an image that used it, in seconds.
    ALTER TABLE files ADD COLUMN seen INTEGER NOT NULL DEFAULT 0;
    UPDATE files SET seen = unixepoch();
    CREATE INDEX held_by_file ON held (digest);
    CREATE INDEX images_by_file ON images (digest);
    CREATE INDEX uses_by_file ON uses (digest);
    CREATE INDEX referrers_by_image ON referrers (repository, digest);
    CREATE INDEX tags_by_image ON tags (repository, digest);
";
/// Databases kept open. Each takes a few file descriptors.
const OPEN: usize = 64;

type Database = Arc<Mutex<Connection>>;

pub struct Store {
    tenants: PathBuf,
    open: Mutex<HashMap<String, Database>>,
    pub(crate) uploads: Uploads,
    limits: Limits,
    /// Of the tenants that did something since the start.
    spaces: Mutex<HashMap<String, Arc<Space>>>,
    /// The tenants of which nothing is to be kept.
    pub(crate) deletions: Deletions,
    /// How many are at work in each tenant.
    inside: Mutex<HashMap<String, usize>>,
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
            uploads: Uploads::default(),
            limits: Limits::default(),
            spaces: Mutex::default(),
            deletions: Deletions::default(),
            inside: Mutex::default(),
            _lock: lock,
        })
    }

    /// With other limits. This is for the start, before anything is counted.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Keeps nothing of the tenants that `deletions` says were deleted.
    pub fn removing(mut self, deletions: Deletions) -> Self {
        self.deletions = deletions;
        self
    }

    /// Whoever reads or writes in a tenant holds this while they do, so that its folder is not removed
    /// under them, or made again after that. `None` if the tenant was deleted.
    pub(crate) fn enter(&self, tenant: &str) -> Option<Inside<'_>> {
        let mut inside = self.inside();
        // With the lock held, or a removal could begin in between.
        if self.deletions.is_deleted(tenant) {
            return None;
        }
        *inside.entry(tenant.into()).or_default() += 1;
        Some(Inside {
            store: self,
            tenant: tenant.into(),
        })
    }

    /// Removes the folder of a deleted tenant. `false` if someone is still at work in it.
    pub(crate) fn remove_tenant(&self, tenant: &str) -> Result<bool, String> {
        if self.inside().contains_key(tenant) {
            return Ok(false);
        }
        let open = |open: &Mutex<HashMap<String, Database>>| {
            open.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(tenant)
        };
        drop(open(&self.open));
        let mut spaces = self.spaces.lock().unwrap_or_else(PoisonError::into_inner);
        spaces.remove(tenant);
        drop(spaces);
        let folder = self.tenants.join(tenant);
        self.uploads.forget(&folder);
        let wrong = |problem: io::Error| format!("{}: {problem}", folder.display());
        match fs::remove_dir_all(&folder) {
            Err(problem) if problem.kind() != io::ErrorKind::NotFound => Err(wrong(problem)),
            // So that it stays gone after a power cut.
            _ => File::open(&self.tenants)
                .and_then(|tenants| tenants.sync_all())
                .map_err(wrong)
                .map(|()| true),
        }
    }

    fn inside(&self) -> MutexGuard<'_, HashMap<String, usize>> {
        self.inside.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The space of a tenant. What it has is added up the first time. The database must not be locked
    /// by the caller.
    pub fn space(&self, tenant: &str) -> Result<Arc<Space>, String> {
        let mut spaces = self.spaces.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(space) = spaces.get(tenant) {
            return Ok(space.clone());
        }
        let mut used = 0;
        if let Some(db) = self.tenant(tenant, false)? {
            let sum = format!("SELECT coalesce(sum({COST}), 0) FROM files");
            let sum = lock(&db).query_row(&sum, [], |row| row.get(0));
            used = sum.map_err(text)?;
        }
        let folder = self.tenants.join(tenant).join("uploads");
        let wrong = |problem: io::Error| format!("{}: {problem}", folder.display());
        for name in names(&folder).map_err(wrong)? {
            used += cost(fs::metadata(folder.join(name)).map_err(wrong)?.len());
        }
        let space = Arc::new(Space::new(self.limits, used));
        spaces.insert(tenant.into(), space.clone());
        Ok(space)
    }

    /// How much each tenant has, of those that were counted.
    pub fn used(&self) -> Vec<(String, u64)> {
        let spaces = self.spaces.lock().unwrap_or_else(PoisonError::into_inner);
        let mut all: Vec<_> = spaces
            .iter()
            .map(|(tenant, space)| (tenant.clone(), space.used()))
            .collect();
        all.sort();
        all
    }

    /// The folder with one for each tenant.
    pub fn tenants(&self) -> &Path {
        &self.tenants
    }

    /// One of the files that a repository has. Images are not among them.
    pub fn file(&self, repository: &Repository, digest: &Digest) -> Result<Option<Found>, String> {
        let Some(db) = self.tenant(repository.tenant(), false)? else {
            return Ok(None);
        };
        // Kept until the file is open, so that it is not deleted before.
        let db = lock(&db);
        let size = db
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

    /// Whether a repository has a file. If it does, the file stays for a while, even if nothing uses it:
    /// whoever asks may be about to push an image that does.
    pub fn ask(&self, repository: &Repository, digest: &Digest) -> Result<Option<Found>, String> {
        let Some(db) = self.tenant(repository.tenant(), false)? else {
            return Ok(None);
        };
        // Before looking. If a cleaning comes in between, the file is gone, and the answer says so.
        if let Err(problem) = see(&lock(&db), digest) {
            // Such as a full disk, which is no reason to refuse to read.
            warn!(about: &repository.about(), "{digest} may be cleaned up too early: {problem}");
        }
        self.file(repository, digest)
    }

    /// An image and its media type.
    pub fn image(
        &self,
        repository: &Repository,
        reference: &Reference,
    ) -> Result<Option<(Found, String)>, String> {
        let Some(db) = self.tenant(repository.tenant(), false)? else {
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
        let db = lock(&db);
        let row = db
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
        let Some(db) = self.tenant(repository.tenant(), false)? else {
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

    /// Starts an upload and says what it is called.
    pub fn begin(
        &self,
        to: &Repository,
        algorithm: Algorithm,
    ) -> Result<(String, Upload), Trouble> {
        self.begin_in(&self.space(to.tenant())?, to, algorithm)
    }

    fn begin_in(
        &self,
        space: &Arc<Space>,
        to: &Repository,
        algorithm: Algorithm,
    ) -> Result<(String, Upload), Trouble> {
        let mut random = [0; 16];
        let filled = SystemRandom::new().fill(&mut random);
        filled.map_err(|_| "there are no random numbers".to_string())?;
        let id = format!("{:032x}", u128::from_be_bytes(random));
        let path = self.unfinished(to, &id).expect("made like one");
        let folder = path.parent().expect("a file is in a folder");
        make_folder(folder).map_err(|problem| Trouble::with(folder.display(), &problem))?;
        Ok((id, self.uploads.begin(&path, algorithm, space)?))
    }

    /// Goes on with an upload to the same repository.
    pub fn resume(&self, to: &Repository, id: &str) -> Result<Upload, Trouble> {
        let path = self.unfinished(to, id).ok_or(Trouble::Unknown)?;
        self.uploads.resume(&path, || self.space(to.tenant()))
    }

    /// How much of an upload is there. `None` if there is no such upload.
    pub fn progress(&self, to: &Repository, id: &str) -> Result<Option<u64>, String> {
        let Some(path) = self.unfinished(to, id) else {
            return Ok(None);
        };
        match fs::metadata(&path) {
            Ok(there) => Ok(Some(there.len())),
            Err(problem) if problem.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(problem) => Err(format!("{}: {problem}", path.display())),
        }
    }

    fn unfinished(&self, to: &Repository, id: &str) -> Option<PathBuf> {
        let ours = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        let good = id.len() == 32 && id.bytes().all(ours);
        let folder = self.tenants.join(to.tenant()).join("uploads");
        good.then(|| folder.join(format!("{id}.{}", to.name())))
    }

    /// Adds an uploaded file to its repository. If its digest is another, it is thrown away, and this is
    /// `false`.
    pub fn finish(
        &self,
        to: &Repository,
        mut upload: Upload,
        digest: &Digest,
    ) -> Result<bool, Trouble> {
        let wrong = |problem: io::Error| Trouble::with(digest, &problem);
        if upload.digest(digest.algorithm()).map_err(wrong)? != *digest {
            upload.discard().map_err(wrong)?;
            return Ok(false);
        }
        let size = upload.size();
        // This can take long, so it comes before the lock.
        upload.save().map_err(wrong)?;
        let db = self.tenant(to.tenant(), true)?;
        let db = db.expect("made if there is none");
        let mut db = lock(&db);
        let mut share = self.place(to, upload, digest)?;
        let change = db.transaction()?;
        let new = list(&change, digest, size)?;
        hold(&change, to, digest)?;
        change.commit()?;
        if new {
            share.keep();
        }
        Ok(true)
    }

    /// Lets a repository have a file that another one of the same tenant has. `false` if that one does
    /// not have it, or belongs to another tenant.
    pub fn mount(&self, to: &Repository, from: &Repository, file: &Digest) -> Result<bool, String> {
        if to.tenant() != from.tenant() || self.ask(from, file)?.is_none() {
            return Ok(false);
        }
        let db = self
            .tenant(to.tenant(), true)?
            .expect("made if there is none");
        let held = hold(&lock(&db), to, file);
        held.map(|()| true).map_err(text)
    }

    /// Adds an image, which is `content`, and points the tags at it. If something that it needs is
    /// not in the repository, nothing happens, and that is returned.
    pub fn put_image(
        &self,
        to: &Repository,
        digest: &Digest,
        image: &Image,
        content: &[u8],
        tags: &[Tag],
    ) -> Result<Vec<Digest>, Trouble> {
        let space = self.space(to.tenant())?;
        let db = self
            .tenant(to.tenant(), true)?
            .expect("made if there is none");
        // Kept until the end, so that nothing which was found is gone by then.
        let mut db = lock(&db);
        let change = db.transaction_with_behavior(TransactionBehavior::Immediate);
        let change = change?;
        let missing = missing(&change, to, &image.needs)?;
        if !missing.is_empty() {
            return Ok(missing);
        }
        let (_, mut upload) = self.begin_in(&space, to, digest.algorithm())?;
        if let Err(trouble) = upload.add(content) {
            // Nobody knows what it is called, and could go on with it.
            let _ = upload.discard();
            return Err(trouble);
        }
        let saved = upload.save();
        saved.map_err(|problem| Trouble::with(digest, &problem))?;
        let mut share = self.place(to, upload, digest)?;
        let new = add(&change, to, digest, image, content.len(), tags)?;
        change.commit()?;
        if new {
            share.keep();
        }
        Ok(missing)
    }

    /// Descriptors of the images about `subject`, in the order of their digests, from the one after
    /// `last`. They have about `most` bytes together. Also says after which one to go on, if there are
    /// more.
    pub fn referrers(
        &self,
        repository: &Repository,
        subject: &Digest,
        kind: Option<&str>,
        last: &str,
        most: usize,
    ) -> Result<(Vec<String>, Option<String>), String> {
        let Some(db) = self.tenant(repository.tenant(), false)? else {
            return Ok((Vec::new(), None));
        };
        let db = lock(&db);
        let query = "SELECT digest, descriptor FROM referrers \
                     WHERE repository = ?1 AND subject = ?2 AND digest > ?3 \
                     AND (?4 IS NULL OR kind = ?4) ORDER BY digest";
        let mut query = db.prepare_cached(query).map_err(text)?;
        let what = params![repository.name(), subject.to_string(), last, kind];
        let mut rows = query.query(what).map_err(text)?;
        let (mut found, mut size, mut end) = (Vec::<String>::new(), 0, None);
        while let Some(row) = rows.next().map_err(text)? {
            if size >= most {
                return Ok((found, end));
            }
            let descriptor: String = row.get(1).map_err(text)?;
            size += descriptor.len();
            found.push(descriptor);
            end = Some(row.get(0).map_err(text)?);
        }
        Ok((found, None))
    }

    /// Gives a file its place. The database has to be locked until the file is listed there, as a cleaning
    /// deletes files that are not.
    fn place(&self, to: &Repository, upload: Upload, digest: &Digest) -> Result<Share, Trouble> {
        let path = self.path(to, digest);
        make_folder(path.parent().expect("a file is in a folder"))
            .and_then(|()| upload.place(&path))
            .map_err(|problem| Trouble::with(path.display(), &problem))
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

    /// The database of a tenant. `None` if there is none and it is not to be made.
    pub(crate) fn tenant(&self, tenant: &str, make: bool) -> Result<Option<Database>, String> {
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

/// Someone at work in a tenant.
pub(crate) struct Inside<'a> {
    store: &'a Store,
    tenant: String,
}

impl Drop for Inside<'_> {
    fn drop(&mut self) {
        let mut inside = self.store.inside();
        if let Some(count) = inside.get_mut(&self.tenant) {
            *count -= 1;
            if *count == 0 {
                inside.remove(&self.tenant);
            }
        }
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
    }
    if version < 2 {
        start.execute_batch(TABLES_2)?;
    }
    start.pragma_update(None, "user_version", VERSION)?;
    start.commit()?;
    Ok(db)
}

/// Says whether the file is new.
fn list(db: &Connection, digest: &Digest, size: u64) -> rusqlite::Result<bool> {
    let there = "SELECT EXISTS (SELECT 1 FROM files WHERE digest = ?)";
    let there: bool = db.query_row(there, [digest.to_string()], |row| row.get(0))?;
    let file = "INSERT INTO files VALUES (?, ?, ?) ON CONFLICT DO UPDATE SET seen = excluded.seen";
    db.execute(file, params![digest.to_string(), size, now()])?;
    Ok(!there)
}

fn see(db: &Connection, file: &Digest) -> rusqlite::Result<()> {
    let seen = "UPDATE files SET seen = ? WHERE digest = ?";
    db.execute(seen, params![now(), file.to_string()])
        .map(|_| ())
}

pub(crate) fn now() -> i64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
    now.map_or(0, |now| i64::try_from(now.as_secs()).unwrap_or(i64::MAX))
}

fn hold(db: &Connection, repository: &Repository, file: &Digest) -> rusqlite::Result<()> {
    let held = "INSERT OR IGNORE INTO held VALUES (?, ?)";
    db.execute(held, params![repository.name(), file.to_string()])
        .map(|_| ())
}

/// Which of `needs` a repository does not have.
fn missing(
    db: &Connection,
    repository: &Repository,
    needs: &[Digest],
) -> rusqlite::Result<Vec<Digest>> {
    let there = "SELECT EXISTS (SELECT 1 FROM held WHERE repository = ?1 AND digest = ?2) \
                 OR EXISTS (SELECT 1 FROM images WHERE repository = ?1 AND digest = ?2)";
    let mut there = db.prepare_cached(there)?;
    let mut missing = Vec::new();
    for one in needs {
        let what = params![repository.name(), one.to_string()];
        if !there.query_row(what, |row| row.get(0))? {
            missing.push(one.clone());
        }
    }
    Ok(missing)
}

fn add(
    db: &Connection,
    repository: &Repository,
    digest: &Digest,
    image: &Image,
    size: usize,
    tags: &[Tag],
) -> rusqlite::Result<bool> {
    let new = list(db, digest, size as u64)?;
    let (name, id) = (repository.name(), digest.to_string());
    let one = "INSERT INTO images VALUES (?, ?, ?) \
               ON CONFLICT DO UPDATE SET media_type = excluded.media_type";
    db.execute(one, params![name, id, image.media_type])?;
    let mut uses = db.prepare_cached("INSERT OR IGNORE INTO uses VALUES (?, ?, ?)")?;
    for one in &image.needs {
        uses.execute(params![name, id, one.to_string()])?;
    }
    if let Some(subject) = &image.subject {
        let descriptor = image.descriptor(digest, size).to_string();
        db.execute(
            "INSERT OR REPLACE INTO referrers VALUES (?, ?, ?, ?, ?)",
            params![name, subject.to_string(), id, image.kind, descriptor],
        )?;
    }
    for tag in tags {
        let tagged = "INSERT OR REPLACE INTO tags VALUES (?, ?, ?)";
        db.execute(tagged, params![name, tag.as_str(), id])?;
    }
    Ok(new)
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

pub(crate) fn lock(db: &Database) -> MutexGuard<'_, Connection> {
    // A panic rolls back what it was in.
    db.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn text(problem: rusqlite::Error) -> String {
    format!("the database: {problem}")
}
