//! What a Wayland session asks the compositor for, over D-Bus: the screen (GNOME's own
//! `org.gnome.Mutter.ScreenCast`, which records any rect of the screen without a dialog, else the
//! ScreenCast portal, which asks once and is remembered with a restore token), the shortcuts
//! (the GlobalShortcuts portal: GNOME 48+, KDE Plasma 5.27+), and keystrokes for pasting (the
//! RemoteDesktop portal, which asks once too). On X11 the recording reads the X screen directly
//! (`source_for`).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_lite::StreamExt as _;

use super::media::Source;
use crate::capture::scrawl_log;
use crate::model::{CaptureMode, TargetInfo};

/// A PipeWire stream a compositor is sending, open until dropped.
pub struct Stream {
    pub node: u32,
    /// The portal's PipeWire connection; Mutter's streams are on the user's own PipeWire.
    fd: Option<OwnedFd>,
    /// Where the stream sits on the screen (global pixels) and its size, when known.
    pub rect: Option<[f64; 4]>,
    /// The output the portal says it shares (its `mapping_id`, an output name like `DP-1`).
    output: Option<String>,
    stop: Option<flume::Sender<()>>,
}

impl Stream {
    /// The PipeWire fd for `pipewiresrc fd=`, or -1 for the default PipeWire.
    pub fn fd(&self) -> i32 {
        self.fd.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

/// Where to record `target` from.
pub fn source_for(target: &TargetInfo, stopping: &AtomicBool) -> Result<Source> {
    let f = target.frame;
    let rect = [f.x, f.y, f.width, f.height];
    if !super::wayland_session() {
        return Ok(match (target.mode, target.window_id) {
            (CaptureMode::Window, Some(xid)) => Source::X11Window { xid },
            _ => Source::X11 { rect },
        });
    }
    // Hyprland lists every window (`linux::hyprland`), native ones too, so a window is
    // recorded as its rect on the display the portal shares, which is remembered per display.
    if super::session() == super::Session::Hyprland {
        return hyprland_source(target, rect, stopping);
    }
    // An X11 app's window on XWayland can be read like on X11.
    if target.mode == CaptureMode::Window
        && let Some(xid) = target.window_id
    {
        return Ok(Source::X11Window { xid });
    }
    if super::gnome() && target.mode != CaptureMode::Window {
        match mutter_area(rect) {
            Ok(session) => {
                return Ok(Source::PipeWire {
                    session,
                    crop: None,
                });
            }
            Err(error) => scrawl_log(format!("GNOME screencast unavailable: {error:#}")),
        }
    }
    let window = target.mode == CaptureMode::Window;
    let session = portal_screencast(window, stopping)?;
    // The portal records a whole display: keep the part that was asked for.
    let crop = match (target.mode, session.rect) {
        (CaptureMode::Region, Some(shared)) => crop_within(rect, shared),
        _ => None,
    };
    Ok(Source::PipeWire { session, crop })
}

/// `rect` (global pixels) as a crop of the shared display at `shared`: its offset into the
/// display and its size, clamped to the display, with even sizes for H.264. `None` when the
/// display's size isn't known.
fn crop_within(rect: [f64; 4], shared: [f64; 4]) -> Option<[u32; 4]> {
    let [sx, sy, sw, sh] = shared;
    if sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    // The rect's edges, clamped to the display: a rect hanging off the left or top loses that
    // part from its size too, not only from its offset.
    let x = (rect[0] - sx).clamp(0.0, sw);
    let y = (rect[1] - sy).clamp(0.0, sh);
    let right = (rect[0] + rect[2] - sx).clamp(0.0, sw);
    let bottom = (rect[1] + rect[3] - sy).clamp(0.0, sh);
    let w = (right - x).max(2.0).min(sw);
    let h = (bottom - y).max(2.0).min(sh);
    let (x, y) = (x.min(sw - w), y.min(sh - h));
    Some([x as u32, y as u32, (w as u32) & !1, (h as u32) & !1])
}

/// The `portal.json` key for a display's restore token on Hyprland (`screencast@0,0,2560x1440`).
fn display_token_key(rect: [f64; 4]) -> String {
    let [x, y, w, h] = rect.map(|v| v.round() as i64);
    format!("screencast@{x},{y},{w}x{h}")
}

/// Hyprland: the display under `rect`'s centre through the ScreenCast portal, cropped to `rect`
/// for an area or a window. Hyprland's portal shares one display per session and restores the
/// one a token names, so each display keeps its own token: the first recording on a display
/// asks which to share, later ones start without asking.
fn hyprland_source(target: &TargetInfo, rect: [f64; 4], stopping: &AtomicBool) -> Result<Source> {
    let monitor = super::monitor_at(rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
    let key = monitor
        .as_ref()
        .map_or_else(|| "screencast".to_owned(), |m| display_token_key(m.rect));
    let mut session = portal_screencast_keyed(false, &key, stopping)?;
    let named = session.output.as_deref().and_then(|name| {
        super::x11::randr_monitors()
            .into_iter()
            .find(|(output, _)| output == name)
            .map(|(_, rect)| rect)
    });
    let displays: Vec<[f64; 4]> = super::monitors().iter().map(|m| m.rect).collect();
    session.rect = shared_display(
        session.rect,
        named,
        monitor.as_ref().map(|m| m.rect),
        &displays,
        super::hyprland::rect_to_root,
    );
    if let (Some(shared), Some(asked)) = (session.rect, monitor.as_ref())
        && ((shared[0] - asked.rect[0]).abs() >= 1.0 || (shared[1] - asked.rect[1]).abs() >= 1.0)
    {
        // The person shared another display than the one under the pointer: the token just
        // saved restores that display, so it's kept under that display's key.
        scrawl_log(format!("portal: shared {shared:?}, not the display at {:?}", asked.rect));
        save_token(&display_token_key(shared), saved_token(&key).as_deref());
        save_token(&key, None);
        // Clicks, ink and the crop are placed against the display that was asked for, so a
        // recording of another one would put them all in the wrong place. The choice is kept
        // for that display; this recording stops (dropping `session` ends it).
        bail!(
            "Another display was shared than the one being recorded. Choose the display under \
             the pointer in the sharing dialog, or start the recording on the other display"
        );
    }
    let crop = match (target.mode, session.rect) {
        (CaptureMode::Region | CaptureMode::Window, Some(shared)) => crop_within(rect, shared),
        _ => None,
    };
    Ok(Source::PipeWire { session, crop })
}

/// Where the display Hyprland's portal shared is, in root pixels. xdg-desktop-portal-hyprland
/// (1.4) reports every stream at (0, 0) but names its output (`mapping_id`), and XWayland's
/// RandR monitors carry the same names, so a named output (`named`, its root rect) settles it.
/// A position other than (0, 0) would be in Hyprland's layout, which differs from the root
/// window's, so it's moved into root pixels (`to_root`). Otherwise the display is found by its
/// size, the one asked for first; with no size either, it's assumed to be the one asked for.
fn shared_display(
    reported: Option<[f64; 4]>,
    named: Option<[f64; 4]>,
    asked: Option<[f64; 4]>,
    displays: &[[f64; 4]],
    to_root: impl Fn([f64; 4]) -> [f64; 4],
) -> Option<[f64; 4]> {
    if named.is_some() {
        return named;
    }
    match reported {
        Some([x, y, sw, sh]) if x == 0.0 && y == 0.0 => {
            let same = |r: &[f64; 4]| (r[2] - sw).abs() < 1.0 && (r[3] - sh).abs() < 1.0;
            asked
                .filter(same)
                .or_else(|| displays.iter().copied().find(same))
                .or(reported)
        }
        Some(rect) => Some(to_root(rect)),
        None => asked,
    }
}

// MARK: GNOME's screencast

/// `org.gnome.Mutter.ScreenCast.Session.RecordArea`: any rect of the screen (logical pixels,
/// which are XWayland's at scale 1), with the pointer drawn in, no dialog.
fn mutter_area(rect: [f64; 4]) -> Result<Stream> {
    let (ready_tx, ready_rx) = flume::bounded::<Result<u32>>(1);
    let (stop_tx, stop_rx) = flume::bounded::<()>(1);
    std::thread::Builder::new()
        .name("scrawl-mutter-screencast".into())
        .spawn(move || {
            let run = || -> Result<(zbus::blocking::Connection, zbus::zvariant::OwnedObjectPath, u32)> {
                let bus = zbus::blocking::Connection::session()?;
                let cast = zbus::blocking::Proxy::new(
                    &bus,
                    "org.gnome.Mutter.ScreenCast",
                    "/org/gnome/Mutter/ScreenCast",
                    "org.gnome.Mutter.ScreenCast",
                )?;
                let props: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
                let session_path: zbus::zvariant::OwnedObjectPath =
                    cast.call("CreateSession", &(props,))?;
                let session = zbus::blocking::Proxy::new(
                    &bus,
                    "org.gnome.Mutter.ScreenCast",
                    session_path.clone(),
                    "org.gnome.Mutter.ScreenCast.Session",
                )?;
                let mut props: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
                // 1: the pointer drawn into the frames.
                props.insert("cursor-mode", zbus::zvariant::Value::U32(1));
                props.insert("is-recording", zbus::zvariant::Value::Bool(true));
                let [x, y, w, h] = rect.map(|v| v.round() as i32);
                let stream_path: zbus::zvariant::OwnedObjectPath =
                    session.call("RecordArea", &(x, y, w, h, props))?;
                let stream = zbus::blocking::Proxy::new(
                    &bus,
                    "org.gnome.Mutter.ScreenCast",
                    stream_path,
                    "org.gnome.Mutter.ScreenCast.Stream",
                )?;
                let mut added = stream.receive_signal("PipeWireStreamAdded")?;
                session.call_method("Start", &())?;
                let node: u32 = added
                    .next()
                    .context("No stream")?
                    .body()
                    .deserialize()?;
                Ok((bus, session_path, node))
            };
            match run() {
                Ok((bus, session_path, node)) => {
                    let _ = ready_tx.send(Ok(node));
                    let _ = stop_rx.recv();
                    let _ = bus.call_method(
                        Some("org.gnome.Mutter.ScreenCast"),
                        session_path.as_str(),
                        Some("org.gnome.Mutter.ScreenCast.Session"),
                        "Stop",
                        &(),
                    );
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
        })?;
    let node = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| anyhow!("GNOME's screencast didn't answer"))??;
    Ok(Stream {
        node,
        fd: None,
        rect: Some(rect),
        output: None,
        stop: Some(stop_tx),
    })
}

// MARK: The ScreenCast portal

fn state_path() -> PathBuf {
    super::local_dir().join("portal.json")
}

fn saved_token(key: &str) -> Option<String> {
    let bytes = std::fs::read(state_path()).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value[key].as_str().map(str::to_owned)
}

/// The person closed the screen-sharing dialog, or chose nothing in it.
#[derive(Debug)]
struct SharingCancelled;

impl std::fmt::Display for SharingCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Screen sharing was cancelled: no screen was chosen in the dialog")
    }
}

impl std::error::Error for SharingCancelled {}

/// A portal request's answer as an error. The call itself going through says nothing about
/// the answer: Hyprland's portal shows its picker inside `SelectSources` and ends the session
/// when the picker returns nothing, so `Start` on it would only report "Invalid session".
fn portal_answer(error: ashpd::Error) -> anyhow::Error {
    match error {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => SharingCancelled.into(),
        other => anyhow::Error::new(other).context("The screen-sharing dialog failed"),
    }
}

fn save_token(key: &str, token: Option<&str>) {
    // One read, change and write at a time: the portal threads and the recording both save.
    static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _saving = SAVING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = state_path();
    let mut value: serde_json::Value = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    value[key] = token.map_or(serde_json::Value::Null, |t| t.into());
    if let Err(error) = write_private(&path, value.to_string().as_bytes()) {
        scrawl_log(format!("portal: could not save {}: {error}", path.display()));
    }
}

/// Writes `path` whole or not at all: a temporary file beside it (owner-only, since restore
/// tokens let a desktop skip its sharing dialog) renamed over it. Writing in place would leave
/// an empty or half-written `portal.json` if Scrawl died midway, and every saved choice with it.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    // A leftover from a copy that died midway could have other permissions: start afresh.
    let _ = std::fs::remove_file(&temp);
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// A display (or a window, `window`) through the ScreenCast portal. The first time, the
/// desktop asks which; the answer is remembered (a restore token), so later recordings start
/// without asking.
fn portal_screencast(window: bool, stopping: &AtomicBool) -> Result<Stream> {
    let key = if window {
        "screencast-window"
    } else {
        "screencast"
    };
    portal_screencast_keyed(window, key, stopping)
}

/// `portal_screencast`, with its restore token saved under `key` in `portal.json`.
fn portal_screencast_keyed(window: bool, key: &str, stopping: &AtomicBool) -> Result<Stream> {
    use ashpd::desktop::PersistMode;
    use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};

    let key = key.to_owned();
    let thread_key = key.clone();
    if super::hyprland::active() {
        super::hyprland::share_request_started();
    }
    type Shared = (u32, OwnedFd, Option<[f64; 4]>, Option<String>);
    let (ready_tx, ready_rx) = flume::bounded::<Result<Shared>>(1);
    let (stop_tx, stop_rx) = flume::bounded::<()>(1);
    std::thread::Builder::new()
        .name("scrawl-portal-screencast".into())
        .spawn(move || {
            futures_lite::future::block_on(async move {
                let run = async {
                    let proxy = Screencast::new().await?;
                    let session = proxy.create_session().await?;
                    let request = async {
                        let token = saved_token(&thread_key);
                        let kind = if window {
                            SourceType::Window
                        } else {
                            SourceType::Monitor
                        };
                        proxy
                            .select_sources(
                                &session,
                                CursorMode::Embedded,
                                kind.into(),
                                false,
                                token.as_deref(),
                                // Windows come and go: ask each time for one.
                                if window {
                                    PersistMode::DoNot
                                } else {
                                    PersistMode::ExplicitlyRevoked
                                },
                            )
                            .await?
                            .response()
                            .map_err(portal_answer)?;
                        let streams = proxy
                            .start(&session, None)
                            .await?
                            .response()
                            .map_err(portal_answer)?;
                        if !window {
                            save_token(&thread_key, streams.restore_token());
                        }
                        let stream = streams.streams().first().context("Nothing was shared")?;
                        let rect = match (stream.position(), stream.size()) {
                            (Some((x, y)), Some((w, h))) => {
                                Some([f64::from(x), f64::from(y), f64::from(w), f64::from(h)])
                            }
                            _ => None,
                        };
                        let output = stream.mapping_id().map(str::to_owned);
                        let node = stream.pipe_wire_node_id();
                        let fd = proxy.open_pipe_wire_remote(&session).await?;
                        anyhow::Ok((node, fd, rect, output))
                    };
                    let cancelled = async {
                        let _ = stop_rx.recv_async().await;
                        bail!("Screen sharing was cancelled")
                    };
                    match futures_lite::future::race(request, cancelled).await {
                        Ok(shared) => anyhow::Ok((proxy, session, shared)),
                        Err(error) => {
                            let _ = session.close().await;
                            Err(error)
                        }
                    }
                };
                match run.await {
                    Ok((_proxy, session, shared)) => {
                        let _ = ready_tx.send(Ok(shared));
                        let _ = stop_rx.recv_async().await;
                        let _ = session.close().await;
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                }
            });
        })?;
    // The first time the desktop asks which display, so wait for the person to choose.
    let deadline = std::time::Instant::now() + Duration::from_secs(120);
    let (node, fd, rect, output) = loop {
        if stopping.load(Ordering::Acquire) || std::time::Instant::now() >= deadline {
            let _ = stop_tx.try_send(());
            // Hyprland's portal leaves its dialog up when the session closes.
            if super::hyprland::active() {
                super::hyprland::close_share_dialog();
            }
            bail!("Screen sharing was cancelled or the dialog wasn't answered");
        }
        match ready_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(stream)) => break stream,
            Ok(Err(error)) => {
                // A cancel in the dialog says nothing about the saved choice: keep it.
                if !error.is::<SharingCancelled>() {
                    save_token(&key, None);
                }
                return Err(error);
            }
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(error) => return Err(error.into()),
        }
    };
    Ok(Stream {
        node,
        fd: Some(fd),
        rect,
        output,
        stop: Some(stop_tx),
    })
}

// MARK: Shortcuts

/// Binds Scrawl's shortcuts with the GlobalShortcuts portal and calls `pressed` with
/// `record` or `paste` when one goes down. `Err` when the desktop has no such portal (GNOME
/// before 48), so the caller can fall back to a desktop keybinding (`bind_gnome_keybindings`).
pub fn global_shortcuts(
    record_trigger: String,
    paste_trigger: Option<String>,
    pressed: impl Fn(&str) + Send + 'static,
) -> Result<()> {
    use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
    let (ready_tx, ready_rx) = flume::bounded::<Result<()>>(1);
    std::thread::Builder::new()
        .name("scrawl-global-shortcuts".into())
        .spawn(move || {
            futures_lite::future::block_on(async move {
                let setup = async {
                    let proxy = GlobalShortcuts::new().await?;
                    let session = proxy.create_session().await?;
                    let mut shortcuts = vec![
                        NewShortcut::new("record", "Record the screen, or finish recording")
                            .preferred_trigger(record_trigger.as_str()),
                    ];
                    if let Some(paste_trigger) = &paste_trigger {
                        shortcuts.push(
                            NewShortcut::new("paste", "Paste the latest capture")
                                .preferred_trigger(paste_trigger.as_str()),
                        );
                    }
                    let bound = proxy
                        .bind_shortcuts(&session, &shortcuts, None)
                        .await?
                        .response()?;
                    // Plasma 5.27 returns success with an empty list. That is not a binding:
                    // let the caller try native bindings rather than silently losing shortcuts.
                    if !shortcuts_bound(
                        paste_trigger.is_some(),
                        bound
                            .shortcuts()
                            .iter()
                            .map(|s| (s.id(), s.trigger_description())),
                    ) {
                        let _ = session.close().await;
                        bail!("The desktop did not bind both shortcuts");
                    }
                    let activated = proxy.receive_activated().await?;
                    anyhow::Ok((proxy, session, activated))
                };
                match setup.await {
                    Ok((_proxy, _session, mut activated)) => {
                        let _ = ready_tx.send(Ok(()));
                        while let Some(event) = activated.next().await {
                            pressed(event.shortcut_id());
                        }
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                }
            });
        })?;
    ready_rx
        .recv_timeout(Duration::from_secs(60))
        .map_err(|_| anyhow!("The shortcuts portal didn't answer"))?
}

/// Whether every shortcut that was requested (paste only while it is set) came back bound.
fn shortcuts_bound<'a>(
    paste: bool,
    shortcuts: impl Iterator<Item = (&'a str, &'a str)> + Clone,
) -> bool {
    let ids: &[&str] = if paste { &["record", "paste"] } else { &["record"] };
    ids.iter().all(|id| {
        shortcuts
            .clone()
            .any(|(bound, trigger)| bound == *id && !trigger.is_empty())
    })
}

/// The portal's trigger syntax for a shortcut (`ALT+SHIFT+s`), from its Carbon bits and key.
pub fn portal_trigger(carbon_modifiers: u32, key: &str) -> String {
    use crate::capture::{CARBON_CMD_KEY, CARBON_CONTROL_KEY, CARBON_OPTION_KEY, CARBON_SHIFT_KEY};
    let mut parts = Vec::new();
    for (bit, name) in [
        (CARBON_CONTROL_KEY, "CTRL"),
        (CARBON_OPTION_KEY, "ALT"),
        (CARBON_SHIFT_KEY, "SHIFT"),
        (CARBON_CMD_KEY, "LOGO"),
    ] {
        if carbon_modifiers & bit != 0 {
            parts.push(name.to_owned());
        }
    }
    parts.push(key.to_ascii_lowercase());
    parts.join("+")
}

/// GNOME's keybinding syntax (`<Alt><Shift>s`).
pub fn gnome_binding(carbon_modifiers: u32, key: &str) -> String {
    use crate::capture::{CARBON_CMD_KEY, CARBON_CONTROL_KEY, CARBON_OPTION_KEY, CARBON_SHIFT_KEY};
    let mut out = String::new();
    for (bit, name) in [
        (CARBON_CONTROL_KEY, "<Control>"),
        (CARBON_OPTION_KEY, "<Alt>"),
        (CARBON_SHIFT_KEY, "<Shift>"),
        (CARBON_CMD_KEY, "<Super>"),
    ] {
        if carbon_modifiers & bit != 0 {
            out.push_str(name);
        }
    }
    out.push_str(&key.to_ascii_lowercase());
    out
}

const GNOME_KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
const GNOME_PATH: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings";

/// GNOME without the GlobalShortcuts portal (before 48): custom keyboard shortcuts in GNOME's
/// own settings (Settings › Keyboard › Custom Shortcuts lists them) that run
/// `scrawl shortcut record` and `scrawl shortcut paste`, which hand the press to the running app
/// (`super::ipc`). Only Scrawl's own two entries are written or changed.
pub fn bind_gnome_keybindings(bindings: &[(&str, String)]) -> Result<()> {
    let exe = super::app_executable()?;
    let gsettings = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("gsettings")
            .args(args)
            .output()?;
        if !out.status.success() {
            bail!(
                "gsettings {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    let list = gsettings(&["get", GNOME_KEYS, "custom-keybindings"])?;
    let mut paths: Vec<String> = list
        .trim_start_matches("@as")
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|p| p.trim().trim_matches('\'').to_owned())
        .filter(|p| !p.is_empty())
        .collect();
    for (id, binding) in bindings {
        let path = format!("{GNOME_PATH}/scrawl-{id}/");
        if !paths.contains(&path) {
            paths.push(path.clone());
        }
        let schema = format!("{GNOME_KEYS}.custom-keybinding:{path}");
        let command = format!("'{}' shortcut {id}", exe.display());
        gsettings(&[
            "set",
            &schema,
            "name",
            &gvariant_string(&format!("Scrawl: {id}")),
        ])?;
        gsettings(&["set", &schema, "command", &gvariant_string(&command)])?;
        gsettings(&["set", &schema, "binding", &gvariant_string(binding)])?;
    }
    let value = format!(
        "[{}]",
        paths
            .iter()
            .map(|p| format!("'{p}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    gsettings(&["set", GNOME_KEYS, "custom-keybindings", &value])?;
    Ok(())
}

/// A string as GVariant text, which `gsettings set` reads: `"…"` with `\\` and `"` escaped.
fn gvariant_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

// MARK: Keystrokes

/// Ctrl+V (or Ctrl+Shift+V) into the focused app through the RemoteDesktop portal: Wayland lets
/// no app send another keystrokes. The desktop asks once; the answer is remembered.
pub fn send_paste(shift: bool) -> Result<()> {
    use ashpd::desktop::PersistMode;
    use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop};
    const CTRL: i32 = 0xffe3; // XK_Control_L
    const SHIFT: i32 = 0xffe1; // XK_Shift_L
    const V: i32 = 0x76; // XK_v
    futures_lite::future::block_on(async move {
        let proxy = RemoteDesktop::new().await?;
        let session = proxy.create_session().await?;
        let token = saved_token("remote-desktop");
        // As with screen sharing, the call going through says nothing about the answer: a
        // desktop that asks here and is told no ends the session, and `Start` would fail on it.
        let selected = proxy
            .select_devices(
                &session,
                DeviceType::Keyboard.into(),
                token.as_deref(),
                PersistMode::ExplicitlyRevoked,
            )
            .await?
            .response();
        if let Err(error) = selected {
            let _ = session.close().await;
            if matches!(
                error,
                ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)
            ) {
                // A no to this dialog says nothing about the saved choice: keep it.
                bail!("Pasting was cancelled: the desktop wasn't allowed to type for Scrawl");
            }
            save_token("remote-desktop", None);
            return Err(anyhow::Error::new(error).context("The remote-control dialog failed"));
        }
        let started = proxy.start(&session, None).await?.response();
        let started = match started {
            Ok(started) => started,
            Err(error) => {
                save_token("remote-desktop", None);
                return Err(error.into());
            }
        };
        save_token("remote-desktop", started.restore_token());
        let mut keys = vec![CTRL];
        if shift {
            keys.push(SHIFT);
        }
        keys.push(V);
        for &key in &keys {
            proxy
                .notify_keyboard_keysym(&session, key, KeyState::Pressed)
                .await?;
        }
        for &key in keys.iter().rev() {
            proxy
                .notify_keyboard_keysym(&session, key, KeyState::Released)
                .await?;
        }
        let _ = session.close().await;
        anyhow::Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CARBON_OPTION_KEY, CARBON_SHIFT_KEY};

    #[test]
    fn an_empty_success_from_plasma_is_not_a_working_shortcut_backend() {
        let record = ("record", "Alt+Shift+S");
        let paste = ("paste", "Alt+Shift+V");
        assert!(!shortcuts_bound(true, [].into_iter()));
        assert!(!shortcuts_bound(true, [record].into_iter()));
        assert!(!shortcuts_bound(true, [record, ("paste", "")].into_iter()));
        assert!(shortcuts_bound(true, [record, paste].into_iter()));
        // A cleared paste shortcut is not requested, so only record has to come back.
        assert!(shortcuts_bound(false, [record].into_iter()));
        assert!(!shortcuts_bound(false, [].into_iter()));
    }

    #[test]
    fn crops_stay_inside_the_shared_display_with_even_sizes() {
        let display = [2560.0, 0.0, 2560.0, 1080.0];
        assert_eq!(crop_within([2570.0, 10.0, 301.0, 201.0], display), Some([10, 10, 300, 200]));
        // A window hanging off the right edge is cut at the edge.
        assert_eq!(crop_within([4900.0, 0.0, 400.0, 100.0], display), Some([2340, 0, 220, 100]));
        // Hanging off the left or the top: the part outside comes off the size as well.
        assert_eq!(crop_within([2500.0, 0.0, 400.0, 100.0], display), Some([0, 0, 340, 100]));
        assert_eq!(crop_within([2600.0, -50.0, 100.0, 150.0], display), Some([40, 0, 100, 100]));
        // Wholly outside: a sliver at the nearest edge rather than past it.
        assert_eq!(crop_within([0.0, 0.0, 100.0, 100.0], display), Some([0, 0, 2, 100]));
        assert_eq!(crop_within([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 0.0, 0.0]), None);
        assert_eq!(display_token_key(display), "screencast@2560,0,2560x1080");
    }

    #[test]
    fn the_shared_display_is_placed_in_root_pixels() {
        // Hyprland's layout has DVI-I-1 at (2560, 0); XWayland's root window has it at (0, 0).
        let (wide, tall) = ([2560.0, 0.0, 2560.0, 1080.0], [0.0, 0.0, 2560.0, 1440.0]);
        let displays = [tall, wide];
        let to_root = |r: [f64; 4]| {
            if r[0] >= 2560.0 { [r[0] - 2560.0, r[1], r[2], r[3]] } else { [r[0] + 2560.0, 0.0, r[2], r[3]] }
        };
        let at_origin = Some([0.0, 0.0, 2560.0, 1440.0]);
        // The output the portal names wins over the (0, 0) it reports.
        assert_eq!(shared_display(at_origin, Some(wide), Some(tall), &displays, to_root), Some(wide));
        // A real position is a layout one, moved into root pixels.
        let layout = Some([2560.0, 0.0, 2560.0, 1440.0]);
        assert_eq!(shared_display(layout, None, Some(tall), &displays, to_root), Some(tall));
        // (0, 0) and no name: found by its size, the display asked for first.
        assert_eq!(shared_display(at_origin, None, Some(wide), &displays, to_root), Some(tall));
        assert_eq!(shared_display(None, None, Some(wide), &displays, to_root), Some(wide));
    }

    #[test]
    fn restore_tokens_are_written_whole_and_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("scrawl-portal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("portal.json");
        std::fs::write(&path, "{}").unwrap();
        write_private(&path, br#"{"screencast":"t"}"#).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), r#"{"screencast":"t"}"#);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // Nothing is left beside it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shortcuts_are_written_the_way_each_desktop_reads_them() {
        let mods = CARBON_OPTION_KEY | CARBON_SHIFT_KEY;
        assert_eq!(portal_trigger(mods, "S"), "ALT+SHIFT+s");
        assert_eq!(gnome_binding(mods, "S"), "<Alt><Shift>s");
        assert_eq!(
            gvariant_string("'/a b/scrawl' shortcut record"),
            "\"'/a b/scrawl' shortcut record\""
        );
        assert_eq!(gvariant_string(r#"say "hi"\"#), r#""say \"hi\"\\""#);
    }
}
