//! Files on their way in. One that breaks off can go on later, even after a restart.
//!
//! An upload is a file in `uploads/`, named after what the client calls it and after its repository. So it
//! cannot be used from another one, and nothing else has to be remembered.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use crate::name::{Algorithm, Digest, Hash};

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
    all: Uploads,
}

/// Why an upload cannot go on.
#[derive(Debug)]
pub enum Trouble {
    Busy,
    Unknown,
    Failed(io::Error),
}

impl Uploads {
    /// Starts an upload, or goes on with one. `start` is the algorithm of a new one.
    pub fn open(&self, path: &Path, start: Option<Algorithm>) -> Result<Upload, Trouble> {
        let failed = |problem: io::Error| match problem.kind() {
            io::ErrorKind::NotFound if start.is_none() => Trouble::Unknown,
            _ => Trouble::Failed(problem),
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
        Ok(Upload {
            path: path.into(),
            file,
            size,
            hash,
            gone: false,
            all: self.clone(),
        })
    }

    /// Deletes an upload if nothing was added to it since `time`. Says whether it did.
    pub fn discard_older(&self, path: &Path, time: SystemTime) -> io::Result<bool> {
        // Until the end, so that nobody goes on with it now.
        let mut all = self.lock();
        if matches!(all.get(path), Some(None)) {
            return Ok(false);
        }
        let there = match fs::metadata(path) {
            Err(problem) if problem.kind() == io::ErrorKind::NotFound => return Ok(false),
            there => there?,
        };
        if there.modified()? > time {
            return Ok(false);
        }
        fs::remove_file(path)?;
        all.remove(path);
        Ok(true)
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, Option<Known>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Upload {
    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn add(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.hash.add(bytes);
        self.size += bytes.len() as u64;
        Ok(())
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

    /// Gives a saved file its place, for good.
    pub fn place(mut self, at: &Path) -> io::Result<()> {
        fs::rename(&self.path, at)?;
        self.gone = true;
        File::open(at.parent().expect("a file is in a folder"))?.sync_all()
    }

    pub fn discard(mut self) -> io::Result<()> {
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
            let known = (self.hash.clone(), self.size);
            all.insert(self.path.clone(), Some(known));
        }
    }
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
