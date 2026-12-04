//! Hyprland, through its IPC socket (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE`).
//!
//! On other Wayland desktops Scrawl can't see the pointer over native apps, which app is in
//! front, or bind a shortcut without a portal dialog. Hyprland answers all of that to any client
//! of its socket: the pointer in global layout pixels (`cursorpos`), the focused window and every
//! window with its rect (`activewindow`, `clients`), and Lua it runs in the compositor (`eval`),
//! which binds Scrawl's shortcuts and types the paste. Hyprland's portal has no RemoteDesktop,
//! so without this a paste could not be sent at all.
//!
//! Hyprland's layout and XWayland's root window place the outputs differently, so every point
//! and rect read here is moved into root pixels (`to_root`), which is what the rest of `linux`
//! speaks. Scaled outputs are untested: Scrawl assumes scale 1 with `force_zero_scaling`.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::capture::scrawl_log;

fn socket_dir() -> Option<PathBuf> {
    let signature = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").filter(|s| !s.is_empty())?;
    let dir = super::runtime_dir().join("hypr").join(signature);
    dir.join(".socket.sock").exists().then_some(dir)
}

/// A Hyprland session whose socket answers.
pub fn active() -> bool {
    static ACTIVE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ACTIVE.get_or_init(|| socket_dir().is_some())
}

/// One request on the command socket, and its whole reply.
fn request(command: &str) -> Result<String> {
    let path = socket_dir()
        .context("Not a Hyprland session")?
        .join(".socket.sock");
    let mut stream = UnixStream::connect(&path).context("Hyprland's socket")?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(command.as_bytes())?;
    // Bytes, not a string: a window title from an X11 app can be Latin-1, and one bad byte
    // must not fail the whole `clients` reply.
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply)?;
    Ok(String::from_utf8_lossy(&reply).into_owned())
}

fn json<T: for<'de> Deserialize<'de>>(command: &str) -> Result<T> {
    let reply = request(&format!("j/{command}"))?;
    serde_json::from_str(&reply).with_context(|| format!("Hyprland's {command} reply"))
}

/// Runs Lua in the compositor. Hyprland answers `ok` or the error.
pub fn eval(lua: &str) -> Result<()> {
    let reply = request(&format!("eval {lua}"))?;
    let reply = reply.trim();
    if reply.is_empty() || reply == "ok" {
        Ok(())
    } else {
        bail!("Hyprland: {reply}")
    }
}

/// A Lua string literal.
fn lua_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A string as one shell word (single quotes).
fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

// MARK: Pointer and windows

#[derive(Deserialize)]
struct CursorPos {
    x: f64,
    y: f64,
}

/// Where the pointer is, in global layout pixels, over any window.
pub fn cursor_position() -> Option<(f64, f64)> {
    let pos: CursorPos = json("cursorpos").ok()?;
    Some(to_root(pos.x, pos.y))
}

#[derive(Clone, Debug, Deserialize)]
pub struct Workspace {
    pub id: i64,
}

/// A window, as `clients` and `activewindow` describe it.
#[derive(Clone, Debug, Deserialize)]
pub struct Client {
    pub address: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    pub at: [f64; 2],
    pub size: [f64; 2],
    pub workspace: Workspace,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pid: i64,
    #[serde(default)]
    pub floating: bool,
    /// Shown on every workspace, above the rest.
    #[serde(default)]
    pub pinned: bool,
    #[serde(default, rename = "focusHistoryID")]
    pub focus_history_id: i64,
}

impl Client {
    /// The window's rect in root pixels (`to_root`).
    pub fn rect(&self) -> [f64; 4] {
        rect_to_root([self.at[0], self.at[1], self.size[0], self.size[1]])
    }

    /// The owning process, or 0 when Hyprland doesn't know it.
    pub fn pid(&self) -> u32 {
        u32::try_from(self.pid).unwrap_or(0)
    }

    /// The id Scrawl gives this window (`WindowId::Hyprland`); `window_for_id` reads it back.
    pub fn id(&self) -> super::WindowId {
        super::WindowId::for_hyprland_address(&self.address)
    }
}

/// One of Hyprland's outputs, as its `monitors` reply describes it.
#[derive(Clone, Deserialize)]
struct Output {
    name: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    #[serde(default)]
    scale: f64,
    /// Space bars keep: left, top, right, bottom.
    #[serde(default)]
    reserved: [f64; 4],
    #[serde(default)]
    disabled: bool,
    /// Rotation and flip, as `wl_output`'s transform: odd values turn it a quarter, so its
    /// `width` and `height` (the mode's) are the other way round on the desk.
    #[serde(default)]
    transform: u8,
    #[serde(rename = "activeWorkspace")]
    active_workspace: Option<Workspace>,
    #[serde(rename = "specialWorkspace")]
    special_workspace: Option<Workspace>,
}

impl Output {
    /// Where the output sits in Hyprland's layout (logical pixels).
    fn rect(&self) -> [f64; 4] {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let (w, h) = if self.transform % 2 == 1 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        [self.x, self.y, w / scale, h / scale]
    }
}

/// Hyprland's outputs (`linux::monitors` and the pointer ask often; see `once_a_second`).
fn outputs() -> Vec<Output> {
    static CACHE: Mutex<Option<(std::time::Instant, Vec<Output>)>> = Mutex::new(None);
    super::once_a_second(&CACHE, || {
        json::<Vec<Output>>("monitors")
            .unwrap_or_default()
            .into_iter()
            .filter(|o| !o.disabled)
            .collect()
    })
}

fn contains(rect: [f64; 4], x: f64, y: f64) -> bool {
    x >= rect[0] && y >= rect[1] && x < rect[0] + rect[2] && y < rect[1] + rect[3]
}

/// The work area of the XWayland output `name` at `rect` (root pixels): the output less the
/// space Hyprland's bars reserve. XWayland has no `_NET_WORKAREA` under Hyprland.
pub fn work_area(name: &str, rect: [f64; 4]) -> Option<[f64; 4]> {
    let output = outputs().into_iter().find(|o| o.name == name)?;
    let [left, top, right, bottom] = output.reserved;
    Some([
        rect[0] + left,
        rect[1] + top,
        (rect[2] - left - right).max(1.0),
        (rect[3] - top - bottom).max(1.0),
    ])
}

/// A point in Hyprland's layout as XWayland root pixels, which is what the rest of `linux`
/// speaks. The two spaces differ: XWayland lays the outputs out its own way (here the left
/// display of Hyprland's layout can be the right one in XWayland's), so the point is moved by
/// the offset between its output's two origins, matched by output name.
pub fn to_root(x: f64, y: f64) -> (f64, f64) {
    let (x, y, _) = to_root_scaled(x, y);
    (x, y)
}

/// `to_root`, with how many root pixels a layout pixel is on that output (1 unless XWayland
/// sizes a scaled output in physical pixels).
fn to_root_scaled(x: f64, y: f64) -> (f64, f64, f64) {
    let outputs = outputs();
    let Some(output) = outputs
        .iter()
        .find(|o| contains(o.rect(), x, y))
        .or_else(|| {
            outputs.iter().min_by(|a, b| {
                let d = |o: &&Output| {
                    let [ox, oy, ow, oh] = o.rect();
                    let dx = (ox - x).max(x - (ox + ow)).max(0.0);
                    let dy = (oy - y).max(y - (oy + oh)).max(0.0);
                    dx * dx + dy * dy
                };
                d(a).total_cmp(&d(b))
            })
        })
    else {
        return (x, y, 1.0);
    };
    let Some(root) = super::x11::randr_monitors()
        .into_iter()
        .find(|(name, _)| *name == output.name)
        .map(|(_, rect)| rect)
    else {
        return (x, y, 1.0);
    };
    layout_to_root(output.rect(), root, x, y)
}

/// A point on an output at `layout` (Hyprland's logical pixels) in the same output's `root`
/// rect, with the ratio between the two sizes.
fn layout_to_root(layout: [f64; 4], root: [f64; 4], x: f64, y: f64) -> (f64, f64, f64) {
    let ratio = if layout[2] > 0.0 && root[2] > 0.0 {
        root[2] / layout[2]
    } else {
        1.0
    };
    (
        (x - layout[0]) * ratio + root[0],
        (y - layout[1]) * ratio + root[1],
        ratio,
    )
}

/// A rect in Hyprland's layout as root pixels (moved with the output under its centre).
pub fn rect_to_root(rect: [f64; 4]) -> [f64; 4] {
    let (cx, cy, ratio) = to_root_scaled(rect[0] + rect[2] / 2.0, rect[1] + rect[3] / 2.0);
    let (w, h) = (rect[2] * ratio, rect[3] * ratio);
    [cx - w / 2.0, cy - h / 2.0, w, h]
}

/// The focused window.
pub fn active_window() -> Option<Client> {
    let client: Client = json("activewindow").ok()?;
    (!client.address.is_empty() && client.mapped).then_some(client)
}

/// Windows on the workspaces that are showing, front to back (most recently focused first,
/// floating windows ahead of tiled ones).
pub fn visible_clients() -> Vec<Client> {
    let showing: Vec<i64> = outputs()
        .into_iter()
        .flat_map(|o| [o.active_workspace, o.special_workspace])
        .flatten()
        .map(|w| w.id)
        .filter(|&id| id != 0)
        .collect();
    let mut clients: Vec<Client> = json::<Vec<Client>>("clients")
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.mapped && !c.hidden && showing.contains(&c.workspace.id))
        .filter(|c| c.size[0] > 0.0 && c.size[1] > 0.0)
        .collect();
    clients.sort_by_key(|c| (!c.floating, c.focus_history_id));
    clients
}

/// The window behind a `Client::id`.
pub fn window_for_id(id: super::WindowId) -> Option<Client> {
    json::<Vec<Client>>("clients")
        .ok()?
        .into_iter()
        .find(|c| c.id() == id)
}

/// The class of a window `pid` owns (`firefox`, `chrome-…-Default` for a web app), for its
/// app's name.
pub fn class_of_pid(pid: u32) -> Option<String> {
    json::<Vec<Client>>("clients")
        .ok()?
        .into_iter()
        .find(|c| c.pid() == pid && !c.class.is_empty())
        .map(|c| c.class)
}

/// Focuses a window by its address, for a paste into the app that was in front.
pub fn focus(address: &str) {
    let lua = format!(
        "hl.dispatch(hl.dsp.focus({{ window = {addr} }}))",
        addr = lua_string(&format!("address:{address}"))
    );
    if let Err(error) = eval(&lua) {
        scrawl_log(format!("hyprland: focus {address}: {error:#}"));
    }
}

// MARK: Paste

/// Ctrl+V (Ctrl+Shift+V in a terminal) into the focused window, typed by the compositor, the
/// way Omarchy's universal paste does it. `shift` is Scrawl's own guess; Hyprland's terminal tag
/// wins when the window has one.
pub fn send_paste(shift: bool) -> Result<()> {
    let fallback = if shift { "CTRL SHIFT" } else { "CTRL" };
    let lua = format!(
        r#"local mods = {fallback}
local w = hl.get_active_window()
if w then for _, t in ipairs(w.tags or {{}}) do if t:gsub("%*$", "") == "terminal" then mods = "CTRL SHIFT" end end end
hl.dispatch(hl.dsp.send_key_state({{ mods = mods, key = "V", state = "down" }}))
hl.timer(function() hl.dispatch(hl.dsp.send_key_state({{ mods = mods, key = "V", state = "up" }})) end, {{ timeout = 50, type = "oneshot" }})"#,
        fallback = lua_string(fallback)
    );
    eval(&lua)
}

// MARK: Shortcuts

/// Hyprland's key syntax (`ALT + SHIFT + S`).
pub fn key_combo(carbon_modifiers: u32, key: &str) -> String {
    use crate::capture::{CARBON_CMD_KEY, CARBON_CONTROL_KEY, CARBON_OPTION_KEY, CARBON_SHIFT_KEY};
    let mut parts = Vec::new();
    for (bit, name) in [
        (CARBON_CMD_KEY, "SUPER"),
        (CARBON_CONTROL_KEY, "CTRL"),
        (CARBON_OPTION_KEY, "ALT"),
        (CARBON_SHIFT_KEY, "SHIFT"),
    ] {
        if carbon_modifiers & bit != 0 {
            parts.push(name.to_owned());
        }
    }
    parts.push(key.to_ascii_uppercase());
    parts.join(" + ")
}

/// The binds Scrawl holds, (name, combo), so a config reload can put them back.
static BINDS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The command a bind runs: this executable (or the AppImage) with `shortcut <name>`.
fn shortcut_command(name: &str) -> String {
    let exe = super::app_executable().unwrap_or_else(|_| PathBuf::from("scrawl"));
    format!(
        "{} shortcut {name}",
        shell_word(&exe.to_string_lossy())
    )
}

/// How Scrawl's binds are described in Hyprland (`Scrawl: record`), which is how they're told
/// apart from the person's own in `binds`: every Lua bind there has the same dispatcher.
const BIND_DESCRIPTION: &str = "Scrawl: ";

/// One of Hyprland's binds, as its `binds` reply describes it.
#[derive(Deserialize)]
struct BindInfo {
    #[serde(default)]
    modmask: u32,
    #[serde(default)]
    key: String,
    #[serde(default)]
    submap: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    mouse: bool,
}

/// A modifier mask and key from Hyprland written the way `key_combo` writes them, or `None`
/// for modifiers Scrawl never binds (Caps Lock, Mod2 and the like).
fn combo_for_modmask(modmask: u32, key: &str) -> Option<String> {
    const SHIFT: u32 = 1;
    const CTRL: u32 = 1 << 2;
    const ALT: u32 = 1 << 3;
    const SUPER: u32 = 1 << 6;
    if key.is_empty() || modmask & !(SHIFT | CTRL | ALT | SUPER) != 0 {
        return None;
    }
    let mut parts: Vec<String> = [(SUPER, "SUPER"), (CTRL, "CTRL"), (ALT, "ALT"), (SHIFT, "SHIFT")]
        .into_iter()
        .filter(|(bit, _)| modmask & bit != 0)
        .map(|(_, name)| name.to_owned())
        .collect();
    parts.push(key.to_ascii_uppercase());
    Some(parts.join(" + "))
}

/// The combos something other than Scrawl binds outside a submap (the person's config, an
/// Omarchy default), written as `key_combo` writes them.
fn combos_bound_by_others(binds: &[BindInfo]) -> std::collections::BTreeSet<String> {
    binds
        .iter()
        .filter(|b| b.submap.is_empty() && !b.mouse && !b.description.starts_with(BIND_DESCRIPTION))
        .filter_map(|b| combo_for_modmask(b.modmask, &b.key))
        .collect()
}

/// The Lua that swaps Scrawl's previous binds for `binds`. What Scrawl bound is kept in a Lua
/// global, so a second Scrawl or a rebind removes exactly those. `hl.unbind` removes every bind
/// on a combo, the person's own too, so it's used only on a combo nobody else binds (`taken`
/// lists the rest); on one they do, Scrawl's old bind (the object `hl.bind` returned) is only
/// switched off. Scrawl before this kept bare combos in the list, which are unbound as before.
fn bind_lua(binds: &[(String, String)], taken: &std::collections::BTreeSet<String>) -> String {
    let taken = taken
        .iter()
        .map(|combo| format!("[{}] = true", lua_string(combo)))
        .collect::<Vec<_>>()
        .join(", ");
    // `tostring` is the one safe question for a bind object whose bind has gone (a reload, an
    // unbind): Hyprland 0.56's other methods would follow its dangling pointer.
    let mut lua = format!(
        "scrawl_binds = scrawl_binds or {{}}\n\
         local taken = {{ {taken} }}\n\
         for _, b in ipairs(scrawl_binds) do\n\
         local keys = type(b) == \"table\" and b.keys or b\n\
         if not taken[keys] then pcall(hl.unbind, keys)\n\
         elseif type(b) == \"table\" and tostring(b.bind) ~= \"HL.Keybind(expired)\" then pcall(function() b.bind:set_enabled(false) end) end\n\
         end\n\
         scrawl_binds = {{}}\n",
    );
    for (name, combo) in binds {
        let combo = lua_string(combo);
        let command = lua_string(&shortcut_command(name));
        lua.push_str(&format!(
            "table.insert(scrawl_binds, {{ keys = {combo}, bind = hl.bind({combo}, hl.dsp.exec_cmd({command}), {{ description = {desc} }}) }})\n",
            desc = lua_string(&format!("{BIND_DESCRIPTION}{name}")),
        ));
    }
    lua
}

/// The combos the person's config already binds when Scrawl last looked, so a skipped
/// shortcut is logged when that changes, not on every config reload.
static SKIPPED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Binds what of `wanted` the person's config leaves free, after removing what Scrawl bound
/// before. A combo their config binds already is left to it: both binds would run otherwise.
fn apply_binds(wanted: &[(String, String)]) -> Result<Vec<(String, String)>> {
    let taken = match json::<Vec<BindInfo>>("binds") {
        Ok(binds) => combos_bound_by_others(&binds),
        Err(error) => {
            scrawl_log(format!("hyprland: could not list binds: {error:#}"));
            Default::default()
        }
    };
    let (kept, skipped): (Vec<_>, Vec<_>) = wanted
        .iter()
        .cloned()
        .partition(|(_, combo)| !taken.contains(combo));
    let skipped_combos: Vec<String> = skipped.iter().map(|(_, combo)| combo.clone()).collect();
    let mut last = SKIPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if *last != skipped_combos {
        for (name, combo) in &skipped {
            scrawl_log(format!(
                "hyprland: {combo} is bound in Hyprland's config already, so Scrawl's {name} \
                 shortcut isn't bound; choose another in Settings or free it in the config"
            ));
        }
        *last = skipped_combos;
    }
    drop(last);
    eval(&bind_lua(&kept, &taken))?;
    Ok(kept)
}

/// Binds `binds` (name → combo; an empty combo is left unbound) in Hyprland, each running
/// `scrawl shortcut <name>`, which `linux::ipc` hands to the app. Binds made this way live until
/// Hyprland reloads its config; `watch_reloads` puts them back.
pub fn bind(binds: &[(&str, String)]) -> Result<()> {
    let binds: Vec<(String, String)> = binds
        .iter()
        .filter(|(_, combo)| !combo.is_empty())
        .map(|(name, combo)| ((*name).to_owned(), combo.clone()))
        .collect();
    // Held across the eval, so a config reload's rebind (`follow_events`) can't run between
    // it and storing the binds, and put the old ones back after the new.
    let mut held = BINDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let bound = apply_binds(&binds)?;
    scrawl_log(format!("hyprland: bound {bound:?}"));
    // All that was asked for, so a combo the config frees later is bound after its reload.
    *held = binds;
    drop(held);
    watch_reloads();
    Ok(())
}

/// Hyprland drops binds made over the socket when it reloads its config (Omarchy reloads it on
/// every theme or setting change), so its event socket is watched and they're bound again.
fn watch_reloads() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("scrawl-hyprland-events".into())
            .spawn(|| {
                // Back off while the socket stays away (Hyprland restarting or gone), so the
                // log doesn't gain a line every two seconds forever.
                let mut wait = Duration::from_secs(2);
                loop {
                    let started = std::time::Instant::now();
                    if let Err(error) = follow_events() {
                        scrawl_log(format!("hyprland: event socket: {error:#}"));
                    }
                    if started.elapsed() > Duration::from_secs(60) {
                        wait = Duration::from_secs(2);
                    }
                    std::thread::sleep(wait);
                    wait = (wait * 2).min(Duration::from_secs(300));
                }
            });
    });
}

fn follow_events() -> Result<()> {
    use std::io::BufRead as _;
    let path = socket_dir()
        .context("Not a Hyprland session")?
        .join(".socket2.sock");
    let stream = UnixStream::connect(path)?;
    let mut reader = std::io::BufReader::new(stream);
    let mut line = Vec::new();
    loop {
        line.clear();
        // Raw lines: an event naming a window can carry its title, which needn't be UTF-8.
        if reader.read_until(b'\n', &mut line)? == 0 {
            bail!("closed");
        }
        if line.starts_with(b"configreloaded>>") {
            // Held across the eval, as in `bind`.
            let binds = BINDS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !binds.is_empty()
                && let Err(error) = apply_binds(&binds)
            {
                scrawl_log(format!("hyprland: rebinding after a reload: {error:#}"));
            }
            drop(binds);
            if RULES_DECLARED.load(std::sync::atomic::Ordering::Acquire)
                && let Err(error) = eval(WINDOW_RULES_LUA)
            {
                scrawl_log(format!("hyprland: window rules after a reload: {error:#}"));
            }
        }
    }
}

// MARK: Scrawl's floating windows

/// The title of the recording pill's X window, which `WINDOW_RULES_LUA` matches.
pub const PILL_TITLE: &str = "Scrawl pill";

/// Hyprland hit-tests an override-redirect X window by its rect, ignoring its input shape. One
/// typed as a notification (as GPUI types its pop-ups) gets no pointer at all: Hyprland hands
/// the pointer to the focused window instead, so the pill's buttons took no clicks. The pill is
/// retyped as a normal window, which Hyprland would focus when it maps and whenever the pointer
/// crosses it (`follow_mouse`); these rules stop both, so it takes clicks and never the
/// keyboard from the app being recorded. A managed window also belongs to one workspace (the
/// one its display showed when it first mapped), so the pill stayed out of sight on every
/// other: `pin` shows it on whichever workspace its display shows.
const WINDOW_RULES_LUA: &str = r#"hl.window_rule({ name = "scrawl-pill", match = { class = "^(scrawl|Scrawl)$", title = "^Scrawl pill$" }, no_initial_focus = true, no_follow_mouse = true, pin = true })"#;

static RULES_DECLARED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Declares Scrawl's window rules once (and again after each config reload, which drops them).
/// Returns whether they're in place.
pub fn ensure_window_rules() -> bool {
    use std::sync::atomic::Ordering;
    if RULES_DECLARED.load(Ordering::Acquire) {
        return true;
    }
    match eval(WINDOW_RULES_LUA) {
        Ok(()) => {
            RULES_DECLARED.store(true, Ordering::Release);
            watch_reloads();
            true
        }
        Err(error) => {
            scrawl_log(format!("hyprland: window rules: {error:#}"));
            false
        }
    }
}

// MARK: The share dialog

/// Counts ScreenCast requests, so a closer left over from an earlier one stops looking.
static SHARE_REQUESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The portal's children when Scrawl's latest request started: another app's share dialog,
/// which Scrawl's request waits behind and must never close.
static OTHERS_DIALOGS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// A ScreenCast request is starting: any dialog from here on is its own.
pub fn share_request_started() {
    *OTHERS_DIALOGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = portal_children();
    SHARE_REQUESTS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Closes the share dialog a cancelled ScreenCast request left open. Hyprland's portal runs its
/// picker as a child process and waits for the answer; closing the session doesn't end the
/// picker, so the dialog would stay over every workspace of its display with nothing listening.
/// The portal handles one request at a time, so a picker that wasn't up when Scrawl's request
/// started is Scrawl's; one that was belongs to another app, which Scrawl's waits behind, and is
/// left alone. When the two presses come close together the picker opens after the cancel, so
/// this looks for it for two seconds, or until the next request starts.
pub fn close_share_dialog() {
    use std::sync::atomic::Ordering;
    let request = SHARE_REQUESTS.load(Ordering::Acquire);
    // Read now, before a new request can replace it with a list holding this one's dialog.
    let others = OTHERS_DIALOGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let _ = std::thread::Builder::new()
        .name("scrawl-hyprland-share-dialog".into())
        .spawn(move || {
            for attempt in 0..20 {
                // The first look always counts: the portal shows one dialog at a time, so a
                // dialog up now is the cancelled request's, even if a new request has started
                // (it waits behind this one). Later, a dialog could be the new request's.
                if attempt > 0 && SHARE_REQUESTS.load(Ordering::Acquire) != request {
                    return;
                }
                let pickers: Vec<i32> = portal_children()
                    .into_iter()
                    .filter(|pid| !others.contains(pid))
                    .collect();
                if !pickers.is_empty() {
                    for pid in &pickers {
                        unsafe { libc::kill(*pid, libc::SIGTERM) };
                    }
                    scrawl_log(format!("hyprland: closed the share dialog {pickers:?}"));
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
}

/// The processes this user's `xdg-desktop-portal-hyprland` started (its picker, and the shell
/// it may run it through).
fn portal_children() -> Vec<i32> {
    use std::os::unix::fs::MetadataExt as _;
    let uid = unsafe { libc::getuid() };
    let mut table = Vec::new();
    let mut portals = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        let path = entry.path();
        if path.metadata().map(|m| m.uid()).ok() != Some(uid) {
            continue;
        }
        let Some(parent) = std::fs::read_to_string(path.join("stat"))
            .ok()
            .and_then(|stat| parent_pid(&stat))
        else {
            continue;
        };
        table.push((pid, parent));
        let command = std::fs::read(path.join("cmdline")).unwrap_or_default();
        let program = command.split(|b| *b == 0).next().unwrap_or_default();
        if program.ends_with(b"xdg-desktop-portal-hyprland") {
            portals.push(pid);
        }
    }
    descendants(&table, &portals)
}

/// The parent pid in a `/proc/<pid>/stat` line. The command name sits in brackets and can hold
/// spaces and brackets itself, so the fields are counted from the last `)`.
fn parent_pid(stat: &str) -> Option<i32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Every process below `roots` in a (pid, parent) table, `roots` themselves left out.
fn descendants(table: &[(i32, i32)], roots: &[i32]) -> Vec<i32> {
    let mut found: Vec<i32> = Vec::new();
    let mut parents: Vec<i32> = roots.to_vec();
    while let Some(parent) = parents.pop() {
        for &(pid, of) in table {
            if of == parent && !roots.contains(&pid) && !found.contains(&pid) {
                found.push(pid);
                parents.push(pid);
            }
        }
    }
    found.sort_unstable();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CARBON_CMD_KEY, CARBON_OPTION_KEY, CARBON_SHIFT_KEY};

    #[test]
    fn the_share_dialog_is_found_below_the_portal_only() {
        assert_eq!(parent_pid("42 (sh) S 7 42 42 0 -1"), Some(7));
        assert_eq!(parent_pid("42 (a b) c) R 9 1 1"), Some(9));
        assert_eq!(parent_pid("no brackets"), None);
        // 10 is the portal; 20 its shell, 30 the picker; 40 belongs to something else.
        let table = [(10, 1), (20, 10), (30, 20), (40, 1), (50, 40)];
        assert_eq!(descendants(&table, &[10]), vec![20, 30]);
        assert!(descendants(&table, &[]).is_empty());
    }

    #[test]
    fn shortcuts_are_written_the_way_hyprland_reads_them() {
        assert_eq!(
            key_combo(CARBON_OPTION_KEY | CARBON_SHIFT_KEY, "s"),
            "ALT + SHIFT + S"
        );
        assert_eq!(key_combo(CARBON_CMD_KEY, "F5"), "SUPER + F5");
    }

    #[test]
    fn lua_and_shell_quoting_survive_awkward_paths() {
        assert_eq!(lua_string(r#"a "b" \c"#), r#""a \"b\" \\c""#);
        assert_eq!(shell_word("/it's/scrawl"), r"'/it'\''s/scrawl'");
    }

    #[test]
    fn rebinding_removes_what_scrawl_bound_before() {
        let taken = ["SUPER + RETURN".to_owned()].into_iter().collect();
        let lua = bind_lua(&[("record".into(), "ALT + SHIFT + S".into())], &taken);
        assert!(lua.contains("if not taken[keys] then pcall(hl.unbind, keys)"));
        assert!(lua.contains(r#"local taken = { ["SUPER + RETURN"] = true }"#));
        assert!(lua.contains(r#"keys = "ALT + SHIFT + S", bind = hl.bind("ALT + SHIFT + S""#));
        assert!(lua.contains("shortcut record"));
    }

    #[test]
    fn combos_the_config_binds_are_told_from_scrawls_own() {
        let binds: Vec<BindInfo> = serde_json::from_str(
            r#"[{"modmask":9,"key":"S","submap":"","description":"Scrawl: record","mouse":false},
                {"modmask":64,"key":"Return","submap":"","description":"Terminal","mouse":false},
                {"modmask":13,"key":"v","submap":"","description":"","mouse":false},
                {"modmask":9,"key":"P","submap":"resize","description":"","mouse":false},
                {"modmask":64,"key":"mouse:272","submap":"","description":"","mouse":true},
                {"modmask":2,"key":"X","submap":"","description":"","mouse":false}]"#,
        )
        .unwrap();
        let taken: Vec<String> = combos_bound_by_others(&binds).into_iter().collect();
        assert_eq!(taken, ["CTRL + ALT + SHIFT + V", "SUPER + RETURN"]);
        assert_eq!(
            combo_for_modmask(9, "s").as_deref(),
            Some(key_combo(CARBON_OPTION_KEY | CARBON_SHIFT_KEY, "s").as_str())
        );
    }

    #[test]
    fn clients_parse_with_hyprland_window_ids() {
        let client: Client = serde_json::from_str(
            r#"{"address":"0x55bca1f25da0","mapped":true,"at":[1,2],"size":[3,4],
                "workspace":{"id":1},"class":"kitty","title":"t","pid":7,"tags":["terminal*"]}"#,
        )
        .unwrap();
        assert!(matches!(client.id(), super::super::WindowId::Hyprland(_)));
        assert_eq!((client.at, client.size), ([1.0, 2.0], [3.0, 4.0]));
    }

    #[test]
    fn rotated_and_scaled_outputs_have_their_size_on_the_desk() {
        let output = |transform: u8, scale: f64| -> Output {
            serde_json::from_value(serde_json::json!({
                "name": "DP-1", "x": 2560, "y": 0, "width": 2560, "height": 1440,
                "scale": scale, "transform": transform,
            }))
            .unwrap()
        };
        assert_eq!(output(0, 1.0).rect(), [2560.0, 0.0, 2560.0, 1440.0]);
        // A quarter turn (1, 3) and flipped quarter turns (5, 7) stand the display up.
        assert_eq!(output(1, 1.0).rect(), [2560.0, 0.0, 1440.0, 2560.0]);
        assert_eq!(output(7, 1.0).rect(), [2560.0, 0.0, 1440.0, 2560.0]);
        assert_eq!(output(2, 2.0).rect(), [2560.0, 0.0, 1280.0, 720.0]);
    }

    #[test]
    fn layout_points_move_into_root_pixels_with_the_outputs_scale() {
        // Same size in both spaces: only the origin moves.
        let (x, y, ratio) =
            layout_to_root([0.0, 180.0, 2560.0, 1080.0], [2560.0, 0.0, 2560.0, 1080.0], 10.0, 190.0);
        assert_eq!((x, y, ratio), (2570.0, 10.0, 1.0));
        // XWayland sizing a scale-2 output in physical pixels: offsets double.
        let (x, y, ratio) =
            layout_to_root([1280.0, 0.0, 1280.0, 720.0], [0.0, 0.0, 2560.0, 1440.0], 1290.0, 10.0);
        assert_eq!((x, y, ratio), (20.0, 20.0, 2.0));
    }
}
