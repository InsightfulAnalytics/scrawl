//! A Unix socket the running app listens on (`$XDG_RUNTIME_DIR/scrawl.sock`), so another
//! `scrawl` process can reach it: `scrawl shortcut record|paste`, which GNOME's custom
//! keybindings run where there's no GlobalShortcuts portal, and a second launch from the app
//! grid, which opens Settings (GNOME without the AppIndicator extension shows no tray icon).

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

fn socket_path() -> PathBuf {
    super::runtime_dir().join("scrawl.sock")
}

/// Sends one line to the running app. `Err` when none is running.
pub fn send(line: &str) -> Result<()> {
    let mut stream =
        UnixStream::connect(socket_path()).context("Scrawl isn't running (start it first)")?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// Whether another copy of the app is listening.
pub fn running() -> bool {
    UnixStream::connect(socket_path()).is_ok()
}

fn open_channel() -> &'static (flume::Sender<()>, flume::Receiver<()>) {
    static OPEN: std::sync::OnceLock<(flume::Sender<()>, flume::Receiver<()>)> =
        std::sync::OnceLock::new();
    OPEN.get_or_init(|| flume::bounded(4))
}

/// A second launch asked the running app to show itself (Settings).
pub fn request_open() {
    let _ = open_channel().0.try_send(());
}

/// Where `request_open`'s requests arrive (the tray hands them to the UI).
pub fn open_requests() -> flume::Receiver<()> {
    open_channel().1.clone()
}

fn lock_path() -> PathBuf {
    super::runtime_dir().join("scrawl.lock")
}

/// The lock that makes this process the one Scrawl app, held until it exits.
static INSTANCE: std::sync::Mutex<Option<OwnedFd>> = std::sync::Mutex::new(None);

/// Takes an exclusive `flock` on `path`, without waiting: `None` while another process holds
/// it. The kernel lets go when the holder exits, however it exits, so a crash leaves no stale
/// lock behind (the file itself stays, harmlessly).
fn try_lock(path: &Path) -> std::io::Result<Option<OwnedFd>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)?;
    // SAFETY: flock on an fd this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(OwnedFd::from(file)));
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Ok(None)
    } else {
        Err(error)
    }
}

/// Makes this process the one Scrawl app (`$XDG_RUNTIME_DIR/scrawl.lock`), taken first thing
/// when the app starts: the socket is only listened on once the UI is up, seconds later, so two
/// launches close together (two quick presses of the record shortcut while Scrawl isn't
/// running) would otherwise both start an app. `false` while another copy holds it. A lock file
/// that can't be opened at all doesn't stop Scrawl starting.
pub fn claim_instance() -> bool {
    let mut held = INSTANCE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if held.is_some() {
        return true;
    }
    match try_lock(&lock_path()) {
        Ok(Some(lock)) => {
            *held = Some(lock);
            true
        }
        Ok(None) => false,
        Err(error) => {
            crate::capture::scrawl_log(format!("ipc: no instance lock: {error}"));
            true
        }
    }
}

/// Another copy of the app holds the instance lock but isn't listening yet: waits (up to
/// `limit`) for it to listen and sends it `line`. `Ok(false)` when that copy went away
/// meanwhile and this process took the lock, so it should start after all.
pub fn send_when_listening(line: &str, limit: Duration) -> Result<bool> {
    let deadline = std::time::Instant::now() + limit;
    loop {
        if send(line).is_ok() {
            return Ok(true);
        }
        if claim_instance() {
            return Ok(false);
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("Scrawl is starting but didn't answer in time");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Listens for lines from other `scrawl` processes and hands each to `handle`. The socket file
/// is only replaced by the copy holding the instance lock: any socket left there then belongs
/// to a copy that has gone, never to a live one.
pub fn listen(handle: impl Fn(&str) + Send + 'static) {
    let path = socket_path();
    if running() {
        crate::capture::scrawl_log("ipc: another Scrawl is listening already");
        return;
    }
    if !claim_instance() {
        crate::capture::scrawl_log("ipc: another Scrawl is starting; not listening");
        return;
    }
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(error) => {
            crate::capture::scrawl_log(format!("ipc: could not listen on {}: {error}", path.display()));
            return;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    let _ = std::thread::Builder::new()
        .name("scrawl-ipc".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                if BufReader::new(stream).read_line(&mut line).is_ok() {
                    handle(line.trim());
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_holder_of_the_instance_lock_at_a_time() {
        let path = std::env::temp_dir().join(format!("scrawl-lock-test-{}", std::process::id()));
        let first = try_lock(&path).unwrap();
        assert!(first.is_some());
        // A second open of the file is refused while the first holds it, as another process is.
        assert!(try_lock(&path).unwrap().is_none());
        drop(first);
        assert!(try_lock(&path).unwrap().is_some());
        let _ = std::fs::remove_file(&path);
    }
}
