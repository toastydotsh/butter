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
    /// Other copies of this request to send at once, each on a connection
    /// of its own, as the protocol's stripes are asked for: the headers of
    /// each copy, in place of `headers`. Only for a body that isn't
    /// streamed.
    pub also: Vec<Vec<(&'static str, String)>>,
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
    /// The headers the protocol reads: those named `butter-...`, and
    /// `server-timing`, with lowercase names.
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
    /// The answers to the request's other copies, in their order.
    pub others: Vec<io::Result<Response>>,
}

pub trait Transport {
    /// Sends `request` and returns the response, whatever its status.
    /// Redirects are never followed: they come back as responses.
    fn send(&self, request: Request) -> io::Result<Response>;
}

/// Fails a transfer that slows to less than `min_bytes` per `window` of
/// the host's time, such as a host that sends a byte at a time, which a
/// timeout per read never catches. Only time spent waiting on the host
/// counts: for a response, the time inside reads, since between them the
/// client is busy with what it read; for a request, the time between
/// reads, since the transport is sending what was read then.
pub struct MinRate<R> {
    inner: R,
    min_bytes: u64,
    window: Duration,
    receiving: bool,
    /// The host's time and the bytes moved in the current window.
    waited: Duration,
    moved: u64,
    /// When the last read returned, for a request.
    last: Option<Instant>,
}

/// The rate butter holds hosts to: 8 KiB/s, over each minute of their time.
const MIN_BYTES: u64 = 8 * 1024 * 60;
const WINDOW: Duration = Duration::from_secs(60);

impl<R> MinRate<R> {
    /// For a response body the client reads.
    pub fn receiving(inner: R) -> Self {
        Self::new(inner, MIN_BYTES, WINDOW, true)
    }

    /// For a request body the transport reads to send.
    pub fn sending(inner: R) -> Self {
        Self::new(inner, MIN_BYTES, WINDOW, false)
    }

    pub fn new(inner: R, min_bytes: u64, window: Duration, receiving: bool) -> Self {
        Self {
            inner,
            min_bytes,
            window,
            receiving,
            waited: Duration::ZERO,
            moved: 0,
            last: None,
        }
    }

    fn count(&mut self, waited: Duration, bytes: usize) -> io::Result<()> {
        self.waited += waited;
        self.moved += bytes as u64;
        // The end of a transfer is never too slow: whatever was left
        // arrived.
        if bytes == 0 || self.waited < self.window {
            return Ok(());
        }
        // Scaled to the window, since a slow read can run past it.
        let needed =
            (self.min_bytes as f64 * self.waited.as_secs_f64() / self.window.as_secs_f64()) as u64;
        if self.moved < needed {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "the host moved only {} bytes in {} seconds",
                    self.moved,
                    self.waited.as_secs()
                ),
            ));
        }
        self.waited = Duration::ZERO;
        self.moved = 0;
        Ok(())
    }
}

impl<R: Read> Read for MinRate<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = Instant::now();
        let read = self.inner.read(buf)?;
        let end = Instant::now();
        let waited = if self.receiving {
            end - start
        } else {
            self.last.map_or(Duration::ZERO, |last| start - last)
        };
        self.last = Some(end);
        self.count(waited, read)?;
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
    fn a_response_slower_than_the_least_rate_fails() {
        let window = Duration::from_millis(40);
        let pause = Duration::from_millis(5);
        let mut slow = MinRate::new(Trickle { chunk: 1, pause }, 1000, window, true);
        let mut buf = [0; 64];
        let failed = (0..100).find_map(|_| slow.read(&mut buf).err()).unwrap();
        assert_eq!(failed.kind(), io::ErrorKind::TimedOut);

        // Far above the least rate, so a sleep that overshoots, as macOS's
        // often do on a busy machine, can't make it look slow.
        let mut fast = MinRate::new(Trickle { chunk: 64, pause }, 1, window, true);
        for _ in 0..30 {
            assert_eq!(fast.read(&mut buf).unwrap(), 64);
        }
    }

    #[test]
    fn a_slow_reader_isnt_blamed_on_the_host() {
        let window = Duration::from_millis(20);
        let instant = Duration::ZERO;
        // The host answers at once; the client takes its time between reads.
        let mut received = MinRate::new(
            Trickle {
                chunk: 1,
                pause: instant,
            },
            1000,
            window,
            true,
        );
        let mut buf = [0; 64];
        for _ in 0..10 {
            assert_eq!(received.read(&mut buf).unwrap(), 1);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Sending, slow reads are the client's own disk.
        let slow_disk = Trickle {
            chunk: 1,
            pause: Duration::from_millis(5),
        };
        let mut sent = MinRate::new(slow_disk, 1000, window, false);
        for _ in 0..10 {
            assert_eq!(sent.read(&mut buf).unwrap(), 1);
        }
    }
}
