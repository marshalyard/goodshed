//! Files on their way in. One that breaks off can go on later, even after a restart.
//!
//! An upload is a file in `uploads/`, named after what the client calls it and after its repository. So it
//! cannot be used from another one, and nothing else has to be remembered.

use std::collections::HashMap;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use crate::name::{Algorithm, Digest, Hash};
use crate::space::{free, Limits, NoSpace, Share, Space};

/// The hash of what is there of an upload so far, and how much that is. It saves reading the file again.
type Known = (Hash, u64);

/// What is known of each upload, or `None` while some request adds to it.
#[derive(Clone, Default)]
pub struct Uploads(Arc<Mutex<HashMap<PathBuf, Option<Known>>>>);

/// An upload that nobody else can add to.
pub struct Upload {
    path: PathBuf,
    file: File,
    size: u64,
    hash: Hash,
    /// It is no longer there under `path`.
    gone: bool,
    share: Share,
    all: Uploads,
}

/// Why an upload cannot go on, or something cannot be stored.
#[derive(Debug)]
pub enum Trouble {
    Busy,
    Unknown,
    /// More than this is not allowed for one file.
    TooLarge(u64),
    /// The tenant has no space left.
    NoSpace(NoSpace),
    /// Nobody has, as the disk is full, or nearly.
    DiskFull(String),
    Failed(String),
}

impl Trouble {
    /// What went wrong with `what`.
    pub fn with(what: impl Display, problem: &io::Error) -> Self {
        let text = format!("{what}: {problem}");
        match problem.kind() {
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::DiskFull(text),
            _ => Self::Failed(text),
        }
    }
}

impl From<NoSpace> for Trouble {
    fn from(none: NoSpace) -> Self {
        Self::NoSpace(none)
    }
}

impl From<String> for Trouble {
    fn from(problem: String) -> Self {
        Self::Failed(problem)
    }
}

impl From<rusqlite::Error> for Trouble {
    fn from(problem: rusqlite::Error) -> Self {
        let full = problem.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull);
        let text = format!("the database: {problem}");
        if full {
            Self::DiskFull(text)
        } else {
            Self::Failed(text)
        }
    }
}

impl Uploads {
    /// Drops what is known of the uploads under `folder`.
    pub(crate) fn forget(&self, folder: &Path) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|path, _| !path.starts_with(folder));
    }

    /// Starts an upload in the space of its tenant.
    pub fn begin(
        &self,
        path: &Path,
        algorithm: Algorithm,
        space: &Arc<Space>,
    ) -> Result<Upload, Trouble> {
        let share = Share::new(space.clone())?;
        let folder = path.parent().expect("a file is in a folder");
        leaves_enough(folder, 0, space.limits())?;
        self.open(path, Some(algorithm), |_| Ok(share))
    }

    /// Goes on with an upload. `space` is only asked for once the upload is there, and nobody else can
    /// add to it.
    pub fn resume(
        &self,
        path: &Path,
        space: impl FnOnce() -> Result<Arc<Space>, String>,
    ) -> Result<Upload, Trouble> {
        self.open(path, None, |size| Ok(Share::of(space()?, size)))
    }

    /// `start` is the algorithm of a new one.
    fn open(
        &self,
        path: &Path,
        start: Option<Algorithm>,
        share: impl FnOnce(u64) -> Result<Share, Trouble>,
    ) -> Result<Upload, Trouble> {
        let failed = |problem: io::Error| match problem.kind() {
            io::ErrorKind::NotFound if start.is_none() => Trouble::Unknown,
            _ => Trouble::with(path.display(), &problem),
        };
        let mut options = OpenOptions::new();
        options.append(true).create_new(start.is_some());
        let known = match self.lock().insert(path.into(), None) {
            Some(None) => return Err(Trouble::Busy),
            Some(known) => known,
            None => None,
        };
        let opened = options.open(path).and_then(|file| {
            let there = file.metadata()?.len();
            let hash = match known {
                Some((hash, size)) if size == there => hash,
                // After a restart, or a write that failed in the middle.
                _ => hash_of(path, start.unwrap_or(Algorithm::Sha256))?,
            };
            Ok((file, there, hash))
        });
        let (file, size, hash) = opened.map_err(|problem| {
            self.lock().remove(path);
            failed(problem)
        })?;
        let share = share(size).inspect_err(|_| {
            self.lock().insert(path.into(), Some((hash.clone(), size)));
        })?;
        Ok(Upload {
            path: path.into(),
            file,
            size,
            hash,
            gone: false,
            share,
            all: self.clone(),
        })
    }

    /// Deletes an upload if nothing was added to it since `time`. Gives the size of what
    /// it deleted.
    pub fn discard_older(&self, path: &Path, time: SystemTime) -> io::Result<Option<u64>> {
        // Until the end, so that nobody goes on with it now.
        let mut all = self.lock();
        if matches!(all.get(path), Some(None)) {
            return Ok(None);
        }
        let there = match fs::metadata(path) {
            Err(problem) if problem.kind() == io::ErrorKind::NotFound => return Ok(None),
            there => there?,
        };
        if there.modified()? > time {
            return Ok(None);
        }
        fs::remove_file(path)?;
        all.remove(path);
        Ok(Some(there.len()))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, Option<Known>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Upload {
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Whether so many bytes more are allowed.
    pub fn fits(&self, more: u64) -> Result<(), Trouble> {
        let size = self.larger(more)?;
        self.share.fits(size)?;
        leaves_enough(&self.path, more, self.share.limits())
    }

    pub fn add(&mut self, bytes: &[u8]) -> Result<(), Trouble> {
        let size = self.larger(bytes.len() as u64)?;
        // Each time, as others write to the disk too.
        leaves_enough(&self.path, bytes.len() as u64, self.share.limits())?;
        self.share.grow(size)?;
        if let Err(problem) = self.file.write_all(bytes) {
            // Some of it may be there, and would count for nobody.
            if self.file.set_len(self.size).is_ok() {
                self.share.shrink(self.size);
            }
            return Err(Trouble::with(self.path.display(), &problem));
        }
        self.hash.add(bytes);
        self.size = size;
        Ok(())
    }

    fn larger(&self, more: u64) -> Result<u64, Trouble> {
        let most = self.share.limits().file;
        let size = self.size.checked_add(more);
        size.filter(|size| *size <= most)
            .ok_or(Trouble::TooLarge(most))
    }

    /// The digest of what is there.
    pub fn digest(&mut self, algorithm: Algorithm) -> io::Result<Digest> {
        if self.hash.algorithm() != algorithm {
            self.hash = hash_of(&self.path, algorithm)?;
        }
        Ok(self.hash.digest())
    }

    /// Makes sure that what was added is there after a power cut.
    pub fn save(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    /// Gives a saved file its place, for good. Its space is still to be kept.
    pub fn place(mut self, at: &Path) -> io::Result<Share> {
        fs::rename(&self.path, at)?;
        self.gone = true;
        File::open(at.parent().expect("a file is in a folder"))?.sync_all()?;
        Ok(self.share.pass_on())
    }

    /// Nobody can go on with it after this.
    pub fn discard(&mut self) -> io::Result<()> {
        if self.gone {
            return Ok(());
        }
        fs::remove_file(&self.path)?;
        self.gone = true;
        Ok(())
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        let mut all = self.all.lock();
        if self.gone {
            all.remove(&self.path);
        } else {
            self.share.keep();
            let known = (self.hash.clone(), self.size);
            all.insert(self.path.clone(), Some(known));
        }
    }
}

/// Whether the disk with `path` has enough space left after `more` bytes. A full one would also stop
/// the deleting that makes space.
fn leaves_enough(path: &Path, more: u64, limits: &Limits) -> Result<(), Trouble> {
    let free = free(path).map_err(|problem| Trouble::with(path.display(), &problem))?;
    let keep = limits.keep_free;
    if free.saturating_sub(more) >= keep {
        return Ok(());
    }
    let text = format!("{free} bytes are free, {more} more are needed, and {keep} are kept free");
    Err(Trouble::DiskFull(text))
}

fn hash_of(path: &Path, algorithm: Algorithm) -> io::Result<Hash> {
    let mut hash = Hash::new(algorithm);
    let mut file = File::open(path)?;
    let mut chunk = vec![0; 128 * 1024];
    loop {
        match file.read(&mut chunk)? {
            0 => return Ok(hash),
            count => hash.add(&chunk[..count]),
        }
    }
}
