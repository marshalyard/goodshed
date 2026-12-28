//! How much each tenant may keep here, and how much it has.
//!
//! What a tenant has is added up once, and then counted along: also what is still arriving, as many
//! uploads at once could pass the limit together otherwise.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Files take whole blocks on a disk. Counted like this, many empty ones are not free.
const BLOCK: u64 = 4096;
/// The same as [`cost`], for the sum of all files in a database.
pub const COST: &str = "(max(size, 1) + 4095) / 4096 * 4096";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of one tenant, with unfinished uploads.
    pub tenant: u64,
    /// Bytes of one file.
    pub file: u64,
    /// Requests of one tenant that send something at the same time.
    pub uploads: usize,
    /// Bytes of the disk that pushes leave free, for all tenants together.
    pub keep_free: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            tenant: 5 << 30,
            file: 2 << 30,
            uploads: 16,
            keep_free: 1 << 30,
        }
    }
}

/// Bytes that can still be written to the disk with `path`.
pub fn free(path: &Path) -> io::Result<u64> {
    let disk = rustix::fs::statvfs(path)?;
    Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
}

/// What a file with `size` bytes counts for.
pub fn cost(size: u64) -> u64 {
    size.max(1).div_ceil(BLOCK).saturating_mul(BLOCK)
}

/// The space of one tenant.
#[derive(Debug)]
pub struct Space {
    limits: Limits,
    now: Mutex<Now>,
}

#[derive(Debug)]
struct Now {
    used: u64,
    uploads: usize,
}

/// There is no space left. It holds how much is, and how much the tenant may have.
#[derive(Debug, PartialEq, Eq)]
pub struct NoSpace {
    pub left: u64,
    pub limit: u64,
}

impl Space {
    pub fn new(limits: Limits, used: u64) -> Self {
        let now = Mutex::new(Now { used, uploads: 0 });
        Self { limits, now }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn used(&self) -> u64 {
        self.now().used
    }

    pub fn give_back(&self, bytes: u64) {
        let mut now = self.now();
        now.used = now.used.saturating_sub(bytes);
    }

    /// Lets a request send something, if not too many do. It counts until the turn is dropped.
    pub fn turn(self: &Arc<Self>) -> Option<Turn> {
        let mut now = self.now();
        if now.uploads >= self.limits.uploads {
            return None;
        }
        now.uploads += 1;
        Some(Turn(self.clone()))
    }

    fn take(&self, bytes: u64, only_ask: bool) -> Result<(), NoSpace> {
        let mut now = self.now();
        let left = self.limits.tenant.saturating_sub(now.used);
        if bytes > left {
            let limit = self.limits.tenant;
            return Err(NoSpace { left, limit });
        }
        if !only_ask {
            now.used += bytes;
        }
        Ok(())
    }

    fn now(&self) -> MutexGuard<'_, Now> {
        self.now.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Turn(Arc<Space>);

impl Drop for Turn {
    fn drop(&mut self) {
        self.0.now().uploads -= 1;
    }
}

/// The space that one file takes. It is given back when this is dropped, unless it is kept.
pub struct Share {
    space: Arc<Space>,
    bytes: u64,
}

impl Share {
    /// For a new file, which is empty.
    pub fn new(space: Arc<Space>) -> Result<Self, NoSpace> {
        let bytes = cost(0);
        space.take(bytes, false)?;
        Ok(Self { space, bytes })
    }

    /// Of a file that was counted before.
    pub fn of(space: Arc<Space>, size: u64) -> Self {
        let bytes = cost(size);
        Self { space, bytes }
    }

    pub fn limits(&self) -> &Limits {
        self.space.limits()
    }

    /// Whether the file could have `size` bytes.
    pub fn fits(&self, size: u64) -> Result<(), NoSpace> {
        self.space.take(self.more(size), true)
    }

    pub fn grow(&mut self, size: u64) -> Result<(), NoSpace> {
        let more = self.more(size);
        self.space.take(more, false)?;
        self.bytes += more;
        Ok(())
    }

    /// After growing for something that did not arrive.
    pub fn shrink(&mut self, size: u64) {
        let less = self.bytes.saturating_sub(cost(size));
        self.space.give_back(less);
        self.bytes -= less;
    }

    /// The file stays, so its space stays taken.
    pub fn keep(&mut self) {
        self.bytes = 0;
    }

    /// The same share for someone else, who then has to keep it.
    pub fn pass_on(&mut self) -> Self {
        let bytes = std::mem::take(&mut self.bytes);
        let space = self.space.clone();
        Self { space, bytes }
    }

    fn more(&self, size: u64) -> u64 {
        cost(size).saturating_sub(self.bytes)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.space.give_back(self.bytes);
    }
}
