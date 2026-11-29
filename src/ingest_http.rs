//! Connection admission and deadlines for ingest. The header has its own short deadline; a
//! body has one sized to its length (`body_deadline`), read only once access was checked from
//! the header, so a client that trickles bytes can't hold the connection slots.

use std::io::{self, Read};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const MAX_CONNECTIONS: usize = 8;
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Connections(Arc<AtomicUsize>);

pub struct Permit(Arc<AtomicUsize>);

impl Connections {
    pub fn acquire(&self) -> Option<Permit> {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_CONNECTIONS).then_some(active + 1)
            })
            .ok()
            .map(|_| Permit(Arc::clone(&self.0)))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `None` is a clean connection close before a request. Always restore the socket's
/// original timeout before returning, including on failure; body readers do not inherit
/// the time left on the header deadline.
pub fn read_header(stream: &mut TcpStream, timeout: Duration) -> io::Result<Option<String>> {
    let previous_timeout = stream.read_timeout()?;
    let result = read_header_until(stream, Instant::now() + timeout);
    stream.set_read_timeout(previous_timeout)?;
    result
}

/// How long a body of `len` bytes may take to arrive: 10 s, plus 4 s per MiB (a floor of about
/// 256 KiB/s), so a client that declares a body and trickles it can't hold a connection slot.
pub fn body_deadline(len: usize) -> Duration {
    Duration::from_secs(10) + Duration::from_secs(4).saturating_mul((len >> 20) as u32 + 1)
}

/// Reads a body of exactly `len` bytes by `timeout` from now. The buffer grows as bytes arrive,
/// so a declared length costs nothing until the data is there. Restores the socket's timeout.
pub fn read_body(stream: &mut TcpStream, len: usize, timeout: Duration) -> io::Result<Vec<u8>> {
    let previous_timeout = stream.read_timeout()?;
    let result = read_body_until(stream, len, Instant::now() + timeout);
    stream.set_read_timeout(previous_timeout)?;
    result
}

fn read_body_until(stream: &mut TcpStream, len: usize, deadline: Instant) -> io::Result<Vec<u8>> {
    const CHUNK: usize = 256 * 1024;
    let mut body = Vec::with_capacity(len.min(CHUNK));
    let mut chunk = vec![0_u8; len.min(CHUNK)];
    while body.len() < len {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP body deadline exceeded",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        let want = (len - body.len()).min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => body.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // A read timeout is `WouldBlock` on Unix.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "HTTP body deadline exceeded",
                ));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(body)
}

/// After answering a request whose body is left unread: stops writing and reads what the client
/// is still sending for a moment (at most `limit` bytes, half a second), so the answer isn't
/// lost to a reset when the socket closes with unread data.
pub fn drain(stream: &mut TcpStream, limit: usize) {
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut discard = [0_u8; 4096];
    let mut read = 0;
    while read < limit {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            break;
        }
        match stream.read(&mut discard) {
            Ok(0) | Err(_) => break,
            Ok(n) => read += n,
        }
    }
}

fn read_header_until(stream: &mut TcpStream, deadline: Instant) -> io::Result<Option<String>> {
    let mut header = Vec::with_capacity(2048);
    let mut byte = [0];
    while header.len() < 16_384 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP header deadline exceeded",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        match stream.read(&mut byte) {
            Ok(0) if header.is_empty() => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => header.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
        if header.ends_with(b"\r\n\r\n") {
            return Ok(Some(String::from_utf8_lossy(&header).into_owned()));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "HTTP header too large",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Shutdown, TcpListener};

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (listener.accept().unwrap().0, client)
    }

    #[test]
    fn connection_limit_releases_capacity_on_drop() {
        let connections = Connections::default();
        let mut permits: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| connections.acquire().unwrap())
            .collect();
        assert!(connections.acquire().is_none());
        permits.pop();
        assert!(connections.acquire().is_some());
    }

    #[test]
    fn a_trickled_body_runs_out_of_time_and_a_whole_one_is_read() {
        let (mut server, mut client) = pair();
        let body_timeout = Some(Duration::from_secs(30));
        server.set_read_timeout(body_timeout).unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..20 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(30));
            }
            client
        });
        let started = Instant::now();
        let err = read_body(&mut server, 1_000, Duration::from_millis(200)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(server.read_timeout().unwrap(), body_timeout);
        drop(writer.join().unwrap());

        let (mut server, mut client) = pair();
        client.write_all(b"hello").unwrap();
        assert_eq!(
            read_body(&mut server, 5, Duration::from_secs(1)).unwrap(),
            b"hello"
        );
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            read_body(&mut server, 5, Duration::from_secs(1))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert!(body_deadline(250 << 20) > Duration::from_secs(600));
        assert!(body_deadline(16 * 1024) < Duration::from_secs(20));
    }

    #[test]
    fn clean_close_before_a_request_is_not_an_error() {
        let (mut server, client) = pair();
        client.shutdown(Shutdown::Write).unwrap();
        assert!(read_header(&mut server, HEADER_TIMEOUT).unwrap().is_none());
    }

    #[test]
    fn header_reader_preserves_body_bytes_and_timeout() {
        let (mut server, mut client) = pair();
        let body_timeout = Some(Duration::from_secs(30));
        server.set_read_timeout(body_timeout).unwrap();
        client
            .write_all(b"POST /ingest HTTP/1.1\r\nContent-Length: 4\r\n\r\ndata")
            .unwrap();
        assert_eq!(
            read_header(&mut server, HEADER_TIMEOUT).unwrap().unwrap(),
            "POST /ingest HTTP/1.1\r\nContent-Length: 4\r\n\r\n"
        );
        assert_eq!(server.read_timeout().unwrap(), body_timeout);
        let mut body = [0; 4];
        server.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"data");
    }

    #[test]
    fn truncated_headers_are_errors_and_restore_the_timeout() {
        let (mut server, mut client) = pair();
        let body_timeout = Some(Duration::from_secs(30));
        server.set_read_timeout(body_timeout).unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert_eq!(
            read_header(&mut server, HEADER_TIMEOUT).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(server.read_timeout().unwrap(), body_timeout);
    }

    #[test]
    fn oversized_headers_are_rejected() {
        let (mut server, mut client) = pair();
        client.write_all(&vec![b'x'; 16_384]).unwrap();
        assert_eq!(
            read_header(&mut server, HEADER_TIMEOUT).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn trickled_headers_have_a_total_deadline() {
        let (mut server, mut client) = pair();
        let writer = std::thread::spawn(move || {
            for _ in 0..50 {
                if client.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let error = read_header(&mut server, Duration::from_millis(100)).unwrap_err();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        assert_eq!(server.read_timeout().unwrap(), None);
        drop(server);
        writer.join().unwrap();
    }

    #[test]
    fn progressing_body_can_outlive_both_header_and_per_read_timeouts() {
        let (mut server, mut client) = pair();
        server
            .set_read_timeout(Some(Duration::from_millis(600)))
            .unwrap();
        client
            .write_all(b"POST /ingest HTTP/1.1\r\nContent-Length: 12\r\n\r\n")
            .unwrap();
        assert!(
            read_header(&mut server, Duration::from_millis(100))
                .unwrap()
                .is_some()
        );
        let started = Instant::now();
        let writer = std::thread::spawn(move || {
            for byte in b"abcdefghijkl" {
                std::thread::sleep(Duration::from_millis(60));
                client.write_all(&[*byte]).unwrap();
            }
        });
        let mut body = [0; 12];
        server.read_exact(&mut body).unwrap();
        assert_eq!(&body, b"abcdefghijkl");
        assert!(started.elapsed() > Duration::from_millis(600));
        writer.join().unwrap();
    }
}
