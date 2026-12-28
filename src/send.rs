//! Sends a file bit by bit, so that its size does not matter for memory.

use std::fs::File;
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use tokio::task::{spawn_blocking, JoinHandle};

/// How much is read at once, and held in memory for each request.
const CHUNK: usize = 128 * 1024;

/// Part of a file.
pub struct Sending {
    left: u64,
    state: State,
    /// Told how many bytes were read, at the end or when the client is gone.
    sent: Option<Box<dyn FnOnce(u64) + Send>>,
    count: u64,
}

enum State {
    Idle(File),
    Reading(JoinHandle<io::Result<(File, Bytes)>>),
    Done,
}

impl Sending {
    /// `length` bytes of the file, from `start`.
    pub fn new(
        mut file: File,
        start: u64,
        length: u64,
        sent: impl FnOnce(u64) + Send + 'static,
    ) -> io::Result<Self> {
        file.seek(SeekFrom::Start(start))?;
        Ok(Self {
            left: length,
            state: State::Idle(file),
            sent: Some(Box::new(sent)),
            count: 0,
        })
    }
}

fn read(mut file: File, length: usize) -> io::Result<(File, Bytes)> {
    let mut chunk = vec![0; length];
    file.read_exact(&mut chunk)?;
    Ok((file, chunk.into()))
}

impl Body for Sending {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        loop {
            match std::mem::replace(&mut self.state, State::Done) {
                State::Idle(file) if self.left > 0 => {
                    let length = usize::try_from(self.left).unwrap_or(CHUNK).min(CHUNK);
                    self.state = State::Reading(spawn_blocking(move || read(file, length)));
                }
                State::Reading(mut reading) => {
                    let Poll::Ready(done) = Pin::new(&mut reading).poll(context) else {
                        self.state = State::Reading(reading);
                        return Poll::Pending;
                    };
                    let (file, chunk) = done.map_err(io::Error::other)??;
                    self.left -= chunk.len() as u64;
                    self.count += chunk.len() as u64;
                    self.state = State::Idle(file);
                    return Poll::Ready(Some(Ok(Frame::data(chunk))));
                }
                State::Idle(_) | State::Done => return Poll::Ready(None),
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.left)
    }
}

impl Drop for Sending {
    fn drop(&mut self) {
        if let Some(sent) = self.sent.take() {
            sent(self.count);
        }
    }
}
