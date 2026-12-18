//! How requests reach a host. Core speaks the protocol through this trait;
//! the CLI provides HTTPS, and tests provide a scripted stand-in.

use std::io::{self, Read};
use std::time::{Duration, Instant};

/// A request to a host.
pub struct Request {
    pub method: &'static str,
    pub url: String,
    /// Header names and values, such as `("Content-Type", "application/json")`.
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

/// A request body.
pub enum Body {
    Empty,
    Bytes(Vec<u8>),
    /// Streamed, such as a push pack in a temporary file.
    Reader(Box<dyn Read + Send>),
}

/// A host's response.
pub struct Response {
    pub status: u16,
    /// The `Content-Type` header, without parameters, or empty.
    pub content_type: String,
    /// Whether the response had a `Content-Encoding` header, which the
    /// protocol forbids.
    pub encoded: bool,
    pub body: Box<dyn Read + Send>,
}

pub trait Transport {
    /// Sends `request` and returns the response, whatever its status.
    /// Redirects are never followed: they come back as responses.
    fn send(&self, request: Request) -> io::Result<Response>;
}

/// Fails a transfer that slows to less than `min_bytes` per `window`, such
/// as a host that sends a byte at a time, which a timeout per read never
/// catches. Each window starts at the first read after the last one ended.
pub struct MinRate<R> {
    inner: R,
    min_bytes: u64,
    window: Duration,
    started: Option<Instant>,
    moved: u64,
}

impl<R> MinRate<R> {
    /// The rate butter holds hosts to: 8 KiB/s, averaged over a minute.
    pub fn standard(inner: R) -> Self {
        Self::new(inner, 8 * 1024 * 60, Duration::from_secs(60))
    }

    pub fn new(inner: R, min_bytes: u64, window: Duration) -> Self {
        Self {
            inner,
            min_bytes,
            window,
            started: None,
            moved: 0,
        }
    }

    fn count(&mut self, bytes: usize) -> io::Result<()> {
        let now = Instant::now();
        let started = *self.started.get_or_insert(now);
        self.moved += bytes as u64;
        if now.duration_since(started) >= self.window {
            if self.moved < self.min_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the transfer slowed to {} bytes in {} seconds",
                        self.moved,
                        self.window.as_secs()
                    ),
                ));
            }
            self.started = Some(now);
            self.moved = 0;
        }
        Ok(())
    }
}

impl<R: Read> Read for MinRate<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.count(read)?;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives `chunk` bytes a read, waiting `pause` before each.
    struct Trickle {
        chunk: usize,
        pause: Duration,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(self.pause);
            let n = self.chunk.min(buf.len());
            buf[..n].fill(b'x');
            Ok(n)
        }
    }

    #[test]
    fn a_transfer_slower_than_the_least_rate_fails() {
        let window = Duration::from_millis(40);
        let pause = Duration::from_millis(5);
        let mut slow = MinRate::new(Trickle { chunk: 1, pause }, 1000, window);
        let mut buf = [0; 64];
        let failed = (0..100).find_map(|_| slow.read(&mut buf).err()).unwrap();
        assert_eq!(failed.kind(), io::ErrorKind::TimedOut);

        let mut fast = MinRate::new(Trickle { chunk: 64, pause }, 64, window);
        for _ in 0..30 {
            assert_eq!(fast.read(&mut buf).unwrap(), 64);
        }
    }
}
