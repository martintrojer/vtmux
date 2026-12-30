//! A pane's PTY master: non-blocking reads into the terminal, queued
//! writes (keys, terminal replies) flushed when the PTY is writable.

use std::cell::Cell;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use mio::unix::SourceFd;
use mio::{Interest, Registry, Token};

#[derive(Debug)]
pub struct PaneIo {
    master: std::fs::File,
    out: OutQueue,
    /// The pane is read (`EV_READ` on `wp->event`): off while every
    /// attached client is a control client that is behind
    /// (server-client.c `server_client_check_pane_buffer`).
    reading: Cell<bool>,
    /// The interest the master is in the poll set with: it leaves it
    /// while neither read nor written.
    armed: Cell<Option<Interest>>,
    /// What [`Self::read`] reads into, kept between reads.
    buf: Vec<u8>,
}

/// Oversized `OutQueue` buffers above this threshold are released back to
/// the allocator once completely drained; smaller bursts keep their capacity.
const OUT_QUEUE_RELEASE_CAP: usize = 1024 * 1024;

/// Bytes queued for a non-blocking fd (PTY or `pipe-pane`): written from
/// the front, which moves on rather than shifting the rest down at every
/// partial write (a big paste or slow pipe reader went quadratic so). The
/// taken front is dropped once it is at least as long as what is left, so
/// each byte moves at most once on average.
#[derive(Debug, Default)]
pub(crate) struct OutQueue {
    buf: Vec<u8>,
    /// Where the bytes not yet written start in `buf`.
    head: usize,
}

impl OutQueue {
    pub(crate) fn from_vec(buf: Vec<u8>) -> Self {
        Self { buf, head: 0 }
    }

    pub(crate) fn pending(&self) -> &[u8] {
        &self.buf[self.head..]
    }

    #[cfg(test)]
    pub(crate) fn head(&self) -> usize {
        self.head
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.head == self.buf.len()
    }

    pub(crate) fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The peer took the first `n` pending bytes.
    pub(crate) fn consume(&mut self, n: usize) {
        self.head = (self.head + n).min(self.buf.len());
        if self.is_empty() {
            if self.buf.capacity() > OUT_QUEUE_RELEASE_CAP {
                self.buf = Vec::new();
            } else {
                self.buf.clear();
            }
            self.head = 0;
        } else if self.head >= self.buf.len() - self.head {
            self.buf.drain(..self.head);
            self.head = 0;
        }
    }
}

/// The most [`PaneIo::read`] takes at once.
const READ_SIZE: usize = 64 * 1024;

/// What a read produced.
pub enum ReadResult {
    Data(Vec<u8>),
    /// Nothing more for now.
    WouldBlock,
    /// EOF or EIO: the slave side is gone.
    Closed,
}

impl PaneIo {
    #[must_use]
    pub fn new(master: OwnedFd) -> Self {
        Self {
            master: std::fs::File::from(master),
            out: OutQueue::default(),
            reading: Cell::new(true),
            armed: Cell::new(None),
            buf: Vec::new(),
        }
    }

    #[must_use]
    pub fn fd(&self) -> &std::fs::File {
        &self.master
    }

    #[must_use]
    pub fn owned(&self) -> std::os::fd::BorrowedFd<'_> {
        self.master.as_fd()
    }

    pub fn register(&self, registry: &Registry, token: Token) -> io::Result<()> {
        let interest = if self.out.is_empty() {
            Interest::READABLE
        } else {
            Interest::READABLE | Interest::WRITABLE
        };
        registry.register(&mut SourceFd(&self.master.as_raw_fd()), token, interest)?;
        self.armed.set(Some(interest));
        Ok(())
    }

    pub fn deregister(&self, registry: &Registry) {
        if self.armed.replace(None).is_some() {
            let _ = registry.deregister(&mut SourceFd(&self.master.as_raw_fd()));
        }
    }

    /// Re-arm: READABLE while the pane is read, WRITABLE while output is
    /// queued; out of the poll set while neither.
    pub fn reregister(&self, registry: &Registry, token: Token) -> io::Result<()> {
        let interest = match (self.reading.get(), !self.out.is_empty()) {
            (true, false) => Interest::READABLE,
            (true, true) => Interest::READABLE | Interest::WRITABLE,
            (false, true) => Interest::WRITABLE,
            (false, false) => {
                self.deregister(registry);
                return Ok(());
            }
        };
        // The same interest with nothing left to write is left alone: the
        // master is read until WouldBlock or put in the backlog, so
        // re-arming it after every read and key (epoll_ctl) did nothing.
        // Output left to write re-arms, as WRITABLE must fire again.
        let armed = self.armed.replace(Some(interest));
        if armed == Some(interest) && self.out.is_empty() {
            return Ok(());
        }
        let fd = &mut SourceFd(&self.master.as_raw_fd());
        if armed.is_some() {
            registry.reregister(fd, token, interest)
        } else {
            registry.register(fd, token, interest)
        }
    }

    /// Whether the pane is read.
    #[must_use]
    pub fn reading(&self) -> bool {
        self.reading.get()
    }

    /// Turn reading on or off (`bufferevent_enable`/`_disable` of
    /// `EV_READ`); [`Self::reregister`] makes it so. Whether it changed.
    pub fn set_reading(&self, on: bool) -> bool {
        self.reading.replace(on) != on
    }

    pub fn read(&mut self) -> ReadResult {
        // Zeroed once, not per read: a key's echo read 64 KB of fresh
        // memory twice (the data, then WouldBlock).
        self.buf.resize(READ_SIZE, 0);
        loop {
            match self.master.read(&mut self.buf) {
                Ok(0) => return ReadResult::Closed,
                Ok(n) => return ReadResult::Data(self.buf[..n].to_vec()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return ReadResult::WouldBlock,
                Err(_) => return ReadResult::Closed,
            }
        }
    }

    /// Bytes queued that the PTY has not taken yet (keys, a paste the
    /// program has not read): a live upgrade carries them.
    #[must_use]
    pub fn queued(&self) -> &[u8] {
        self.out.pending()
    }

    /// Queue bytes to write once the PTY takes them, without trying now
    /// (a live upgrade's carried queue, written from the loop).
    pub fn queue(&mut self, data: &[u8]) {
        self.out.push(data);
    }

    /// Queue bytes and try to write them now.
    pub fn write(&mut self, data: &[u8]) {
        self.out.push(data);
        self.flush();
    }

    /// Write as much queued output as the PTY takes.
    pub fn flush(&mut self) {
        while !self.out.is_empty() {
            match self.master.write(self.out.pending()) {
                Ok(0) => break,
                Ok(n) => self.out.consume(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    /// Tell the pane program its new size (`TIOCSWINSZ`; the kernel sends
    /// the foreground process group SIGWINCH), and the size in pixels
    /// (`ws_xpixel`, `ws_ypixel`).
    pub fn resize(&self, cols: u16, rows: u16, pixels: (u16, u16)) -> io::Result<()> {
        crate::sys::pty::resize(&self.master, cols, rows, pixels)
    }

    /// The size the pty has now (`TIOCGWINSZ`): columns and rows, then
    /// pixels wide and high. The kernel's SIGWINCH compares all four
    /// (`tty_do_resize`).
    pub fn size(&self) -> io::Result<((u16, u16), (u16, u16))> {
        let ws = rustix::termios::tcgetwinsize(&self.master)?;
        Ok(((ws.ws_col, ws.ws_row), (ws.ws_xpixel, ws.ws_ypixel)))
    }

    /// Bytes waiting to be read (`FIONREAD`, window.c
    /// `window_pane_destroy_ready`).
    #[must_use]
    pub fn readable_bytes(&self) -> u64 {
        rustix::io::ioctl_fionread(&self.master).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::{OutQueue, PaneIo};
    use std::io::Read as _;

    #[test]
    fn the_queue_writes_from_the_front_and_compacts() {
        let mut q = OutQueue::default();
        assert!(q.is_empty());
        q.push(b"abcdefgh");
        q.consume(2);
        // 2 taken, 6 left: not compacted yet.
        assert_eq!((q.pending(), q.head), (&b"cdefgh"[..], 2));
        q.push(b"ij");
        assert_eq!(q.pending(), b"cdefghij");
        q.consume(3);
        // 5 taken, 5 left: the front goes.
        assert_eq!((q.pending(), q.head), (&b"fghij"[..], 0));
        assert_eq!(q.buf, b"fghij");
        q.consume(5);
        assert!(q.is_empty());
        assert_eq!((q.buf.len(), q.head), (0, 0));
        // More than is pending (never from a write) empties it.
        q.push(b"xy");
        q.consume(9);
        assert!(q.is_empty());
    }

    /// A 1 MB queue taken 7 bytes a write gives every byte, in order.
    #[test]
    fn small_partial_writes_take_every_byte_in_order() {
        let mut q = OutQueue::default();
        let data: Vec<u8> = (0..1 << 20).map(|i: u32| i.to_le_bytes()[0]).collect();
        q.push(&data);
        let mut taken = Vec::new();
        while !q.is_empty() {
            let n = q.pending().len().min(7);
            taken.extend_from_slice(&q.pending()[..n]);
            q.consume(n);
        }
        assert_eq!(taken, data);
    }

    /// A non-blocking peer that takes only part of a big write: the rest
    /// stays queued, in order, and goes as the peer drains.
    #[test]
    fn a_partial_write_keeps_the_rest_in_order() {
        let (ours, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut io = PaneIo::new(std::os::fd::OwnedFd::from(ours));
        let data: Vec<u8> = (0..1 << 20)
            .map(|i: u32| u8::try_from(i % 251).unwrap())
            .collect();
        io.write(&data);
        assert!(
            !io.queued().is_empty() && io.queued().len() < data.len(),
            "the socket took some, not all"
        );
        let mut got = Vec::new();
        let mut chunk = vec![0; 64 * 1024];
        while got.len() < data.len() {
            let n = peer.read(&mut chunk).unwrap();
            got.extend_from_slice(&chunk[..n]);
            io.flush();
            let left = io.queued().len();
            assert_eq!(
                io.queued(),
                &data[data.len() - left..],
                "the rest, in order"
            );
        }
        assert_eq!(io.queued(), b"");
        assert_eq!(got, data);
    }

    /// Draining a >1 MiB backlog releases its buffer capacity once empty,
    /// while smaller bursts keep their capacity to avoid churn.
    #[test]
    fn oversized_capacity_is_released_only_when_empty() {
        let mut q = OutQueue::default();

        // Small burst (<= 1 MiB): capacity stays after draining.
        let small = vec![b's'; 64 * 1024];
        q.push(&small);
        q.consume(small.len());
        assert!(q.is_empty());
        assert!(q.buf.capacity() >= small.len());

        // Oversized burst (> 1 MiB): kept while non-empty, released once empty.
        let big = vec![b'b'; 2 * 1024 * 1024];
        q.push(&big);
        assert!(q.buf.capacity() > super::OUT_QUEUE_RELEASE_CAP);
        q.consume(big.len() - 1);
        assert!(!q.is_empty());
        assert!(q.buf.capacity() > super::OUT_QUEUE_RELEASE_CAP);
        q.consume(1);
        assert!(q.is_empty());
        assert_eq!(q.buf.capacity(), 0);
        assert_eq!(q.head, 0);
        assert_eq!(q.pending(), b"");
    }
}
