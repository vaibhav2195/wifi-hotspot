#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Debug, PartialEq, Clone, Copy)]
enum BandMode {
    Auto,
    Force2_4GHz,
    Force5GHz,
}

/// Static fallback used only when the live regulatory data from `iw` is unavailable.
fn is_dfs_channel(channel: u32) -> bool {
    (52..=144).contains(&channel)
}

/// Per-channel regulatory flags as reported by the kernel (`iw phy <phy> info`).
#[derive(Clone, Copy, Debug, Default)]
struct ChannelFlags {
    disabled: bool,
    no_ir: bool,
    radar: bool,
}

/// Channel number -> flags for 2.4 GHz and 5 GHz (6 GHz is skipped because its
/// channel numbers overlap with 2.4 GHz and this app does not run 6 GHz APs).
type ChannelMap = std::collections::BTreeMap<u32, ChannelFlags>;

/// Read the live regulatory channel flags for the phy that owns `interface`.
fn query_channel_flags(interface: &str) -> ChannelMap {
    let mut phy_args: Vec<String> = vec!["list".to_string()];
    if let Ok(out) = Command::new("iw").args(["dev", interface, "info"]).output() {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(idx) = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("wiphy ").map(|v| v.trim().to_string()))
        {
            phy_args = vec!["phy".to_string(), format!("phy{}", idx), "info".to_string()];
        }
    }

    let mut map = ChannelMap::new();
    let Ok(out) = Command::new("iw").args(&phy_args).output() else {
        return map;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut in_first_wiphy = false;
    for line in text.lines() {
        if line.starts_with("Wiphy ") {
            // With `iw list`, only use the first phy.
            if in_first_wiphy {
                break;
            }
            in_first_wiphy = true;
            continue;
        }
        // Lines look like: "* 5180.0 MHz [36] (22.0 dBm) (no IR)"
        let l = line.trim();
        let Some(rest) = l.strip_prefix("* ") else { continue };
        let Some(mhz_pos) = rest.find(" MHz [") else { continue };
        let freq: f32 = match rest[..mhz_pos].trim().parse() {
            Ok(f) => f,
            Err(_) => continue,
        };
        if freq >= 5925.0 {
            continue;
        }
        let after = &rest[mhz_pos + " MHz [".len()..];
        let Some(close) = after.find(']') else { continue };
        let Ok(ch) = after[..close].parse::<u32>() else { continue };
        let flags_txt = after[close + 1..].to_ascii_lowercase();
        map.insert(
            ch,
            ChannelFlags {
                disabled: flags_txt.contains("disabled"),
                no_ir: flags_txt.contains("no ir")
                    || flags_txt.contains("passive scan")
                    || flags_txt.contains("no ibss"),
                radar: flags_txt.contains("radar detection"),
            },
        );
    }
    map
}

/// Why a channel cannot host an AP, or `None` if AP mode is allowed on it.
fn ap_restriction(channel: u32, flags: &ChannelMap) -> Option<&'static str> {
    if flags.is_empty() {
        // No live data: fall back to the static DFS range.
        return if is_dfs_channel(channel) { Some("DFS/radar") } else { None };
    }
    match flags.get(&channel) {
        None => Some("not supported by adapter"),
        Some(f) if f.disabled => Some("disabled"),
        Some(f) if f.radar => Some("DFS/radar"),
        Some(f) if f.no_ir => Some("no-IR (no AP beaconing)"),
        Some(_) => None,
    }
}

/// 6 GHz channel numbers overlap 2.4/5 GHz ones (e.g. 6 GHz ch 149), so the
/// frequency decides the band. 6 GHz is not supported for AP mode by this app
/// (and is no-IR on most client adapters).
fn is_6ghz_freq(freq_mhz: u32) -> bool {
    freq_mhz >= 5925
}

/// Like `ap_restriction`, but also uses the frequency (when known, i.e. > 0).
fn channel_restriction(channel: u32, freq_mhz: u32, flags: &ChannelMap) -> Option<&'static str> {
    if is_6ghz_freq(freq_mhz) {
        return Some("6 GHz (AP not supported)");
    }
    ap_restriction(channel, flags)
}

fn is_ap_restricted(channel: u32, flags: &ChannelMap) -> bool {
    ap_restriction(channel, flags).is_some()
}

/// AP-capable channels for a band, from live data (or a safe static list).
fn allowed_ap_channels(five_ghz: bool, flags: &ChannelMap) -> Vec<u32> {
    let fallback: &[u32] = if five_ghz {
        &[36, 40, 44, 48, 149, 153, 157, 161, 165]
    } else {
        &[1, 6, 11]
    };
    if flags.is_empty() {
        return fallback.to_vec();
    }
    flags
        .keys()
        .copied()
        .filter(|&ch| is_5ghz_channel(ch) == five_ghz && !is_ap_restricted(ch, flags))
        .collect()
}

fn is_5ghz_channel(channel: u32) -> bool {
    channel >= 32
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct AvailableChannel {
    channel: u32,
    freq_mhz: u32,
    is_5ghz: bool,
    is_dfs: bool,
    bssid: String,
    ssid: String,
}

#[derive(Clone, Debug)]
struct ConnectedDevice {
    mac: String,
    ip: String,
    hostname: String,
    signal_dbm: i32,
    rx_bytes: u64,
    tx_bytes: u64,
    connected_time_sec: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct BlockedMacEntry {
    mac: String,
    hostname: String,
    blocked_at: String,
}

/// Socket the running instance listens on. Root instances (the normal pkexec case)
/// use /run so unprivileged users cannot squat the path; otherwise a per-user path.
fn instance_socket_path(as_root: bool) -> std::path::PathBuf {
    if as_root {
        return std::path::PathBuf::from("/run/wifi-hotspot.sock");
    }
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) if !dir.is_empty() => std::path::Path::new(&dir).join("wifi-hotspot.sock"),
        _ => {
            let uid = Command::new("id")
                .arg("-u")
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            std::path::PathBuf::from(format!("/tmp/wifi-hotspot-{}.sock", uid))
        }
    }
}

/// Ask an already-running instance to bring its window to the front.
/// Returns true if one answered.
fn activate_existing_instance() -> bool {
    use std::io::Write;
    for path in [instance_socket_path(true), instance_socket_path(false)] {
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&path) {
            let _ = stream.write_all(b"activate\n");
            return true;
        }
    }
    false
}

/// Claim the single-instance socket. A leftover socket from a crashed run is
/// replaced (we only get here after connecting to it failed).
fn claim_instance_socket() -> Option<(std::os::unix::net::UnixListener, std::path::PathBuf)> {
    use std::os::unix::fs::PermissionsExt;
    let path = instance_socket_path(HotspotApp::is_root());
    let _ = std::fs::remove_file(&path);
    let listener = std::os::unix::net::UnixListener::bind(&path).ok()?;
    // Let the unprivileged launcher reach a root-owned instance.
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666));
    Some((listener, path))
}

fn main() -> Result<(), eframe::Error> {
    // The unprivileged helper process that owns the tray icon.
    if std::env::args().any(|a| a == "--tray-helper") {
        run_tray_helper();
    }

    // Used by the launcher before pkexec: exit 0 if an instance was activated, 1 otherwise.
    if std::env::args().any(|a| a == "--activate-existing") {
        std::process::exit(if activate_existing_instance() { 0 } else { 1 });
    }
    // Started from the login autostart entry: stay in the tray.
    let start_hidden = std::env::args().any(|a| a == "--hidden");

    if activate_existing_instance() {
        eprintln!("Wi-Fi Hotspot is already running; brought the existing window to the front.");
        return Ok(());
    }
    let instance = claim_instance_socket();
    let instance_listener = instance.as_ref().and_then(|(l, _)| l.try_clone().ok());
    let socket_path = instance.as_ref().map(|(_, p)| p.clone());

    let (settings, blocked) = load_settings();
    let shared = Shared::new(settings, blocked);
    let ctx_cell: Arc<std::sync::OnceLock<egui::Context>> = Arc::new(std::sync::OnceLock::new());
    let tray = spawn_tray(&shared, ctx_cell.clone(), socket_path.clone());
    let tray_available = tray.is_some();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([480.0, 580.0])
            .with_min_inner_size([380.0, 320.0])
            .with_title("Linux Wi-Fi Hotspot")
            .with_app_id("wifi-hotspot"),
        ..Default::default()
    };
    let app_shared = shared.clone();
    let app_ctx_cell = ctx_cell.clone();
    let result = eframe::run_native(
        "Hotspot App",
        options,
        Box::new(move |cc| {
            let _ = app_ctx_cell.set(cc.egui_ctx.clone());
            if let Some(listener) = instance_listener {
                let ctx = cc.egui_ctx.clone();
                let shared = app_shared.clone();
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        if stream.is_err() {
                            continue;
                        }
                        shared.show_window(&ctx);
                        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                            egui::UserAttentionType::Informational,
                        ));
                    }
                });
            }
            let mut app = HotspotApp::new(app_shared, tray_available);
            app.start_hidden = start_hidden && tray_available;
            Ok(Box::new(app))
        }),
    );

    // The window was really closed (no tray, or "keep running in tray" is off):
    // shut the hotspot down instead of leaving hostapd/dnsmasq orphaned.
    drop(tray);
    if let Some(ctx) = ctx_cell.get() {
        shared.quit(ctx, socket_path.as_deref());
    }
    if let Some(p) = socket_path {
        let _ = std::fs::remove_file(p);
    }
    result
}

/// User settings that survive restarts (see `config_path`).
#[derive(Clone, Debug, PartialEq)]
struct Settings {
    interface: String,
    ssid: String,
    password: String,
    ap_interface: String,
    band_mode: BandMode,
    custom_channel: String,
    auto_resolve_dfs: bool,
    max_connections: u32,
    close_to_tray: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            interface: String::new(),
            ssid: "RustHotspot".to_owned(),
            password: "password123".to_owned(),
            ap_interface: "ap0".to_owned(),
            band_mode: BandMode::Auto,
            custom_channel: "Auto".to_owned(),
            auto_resolve_dfs: true,
            max_connections: 10,
            close_to_tray: true,
        }
    }
}

/// Root (the normal pkexec case) keeps its config in /etc, readable only by root
/// because it holds the hotspot password. Unprivileged runs use the XDG config dir.
fn config_path() -> std::path::PathBuf {
    if HotspotApp::is_root() {
        return std::path::PathBuf::from("/etc/wifi-hotspot/settings.conf");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config")))
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
    base.join("wifi-hotspot").join("settings.conf")
}

fn escape_value(v: &str) -> String {
    v.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t")
}

fn unescape_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Load settings and the blocked-device list. Missing or unreadable file -> defaults.
fn load_settings() -> (Settings, Vec<BlockedMacEntry>) {
    match std::fs::read_to_string(config_path()) {
        Ok(text) => parse_settings(&text),
        Err(_) => (Settings::default(), Vec::new()),
    }
}

fn parse_settings(text: &str) -> (Settings, Vec<BlockedMacEntry>) {
    let mut s = Settings::default();
    let mut blocked = Vec::new();
    for line in text.lines() {
        let Some((key, raw)) = line.split_once('=') else { continue };
        let val = unescape_value(raw);
        match key.trim() {
            "interface" => s.interface = val,
            "ssid" => s.ssid = val,
            "password" => s.password = val,
            "ap_interface" if !val.is_empty() => s.ap_interface = val,
            "band_mode" => {
                s.band_mode = match val.as_str() {
                    "2.4" => BandMode::Force2_4GHz,
                    "5" => BandMode::Force5GHz,
                    _ => BandMode::Auto,
                }
            }
            "channel" if !val.is_empty() => s.custom_channel = val,
            "auto_resolve_dfs" => s.auto_resolve_dfs = val == "true",
            "max_connections" => {
                if let Ok(n) = val.parse::<u32>() {
                    s.max_connections = n.clamp(1, 32);
                }
            }
            "close_to_tray" => s.close_to_tray = val == "true",
            "blocked" => {
                let mut parts = raw.splitn(3, '\t').map(unescape_value);
                let mac = parts.next().unwrap_or_default().trim().to_lowercase();
                if !mac.is_empty() {
                    blocked.push(BlockedMacEntry {
                        mac,
                        hostname: parts.next().unwrap_or_default(),
                        blocked_at: parts.next().unwrap_or_default(),
                    });
                }
            }
            _ => {}
        }
    }
    (s, blocked)
}

/// Write the file atomically (temp file + rename) with mode 0600.
fn write_private_file(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(contents.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)
}

fn save_settings(s: &Settings, blocked: &[BlockedMacEntry]) -> std::io::Result<()> {
    write_private_file(&config_path(), &serialize_settings(s, blocked))
}

fn serialize_settings(s: &Settings, blocked: &[BlockedMacEntry]) -> String {
    let band = match s.band_mode {
        BandMode::Auto => "auto",
        BandMode::Force2_4GHz => "2.4",
        BandMode::Force5GHz => "5",
    };
    let mut out = String::from("# Wi-Fi Hotspot settings (written by the app)\n");
    for (k, v) in [
        ("interface", s.interface.as_str()),
        ("ssid", s.ssid.as_str()),
        ("password", s.password.as_str()),
        ("ap_interface", s.ap_interface.as_str()),
        ("band_mode", band),
        ("channel", s.custom_channel.as_str()),
        ("auto_resolve_dfs", if s.auto_resolve_dfs { "true" } else { "false" }),
        ("close_to_tray", if s.close_to_tray { "true" } else { "false" }),
    ] {
        out.push_str(&format!("{}={}\n", k, escape_value(v)));
    }
    out.push_str(&format!("max_connections={}\n", s.max_connections));
    for b in blocked {
        out.push_str(&format!(
            "blocked={}\t{}\t{}\n",
            escape_value(&b.mac),
            escape_value(&b.hostname),
            escape_value(&b.blocked_at)
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Autostart on login (XDG autostart entry in the desktop user's home)
// ---------------------------------------------------------------------------

/// The desktop user: the one who ran pkexec/sudo, or ourselves. Returns (uid, gid, home).
fn desktop_user() -> Option<(u32, u32, std::path::PathBuf)> {
    let uid = std::env::var("PKEXEC_UID")
        .ok()
        .or_else(|| std::env::var("SUDO_UID").ok())
        .or_else(|| {
            Command::new("id")
                .arg("-u")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })?;
    let out = Command::new("getent").args(["passwd", uid.trim()]).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // name:x:uid:gid:gecos:home:shell
    let f: Vec<&str> = line.split(':').collect();
    if f.len() < 7 {
        return None;
    }
    Some((f[2].parse().ok()?, f[3].parse().ok()?, std::path::PathBuf::from(f[5])))
}

fn autostart_path() -> Option<std::path::PathBuf> {
    desktop_user().map(|(_, _, home)| home.join(".config/autostart/wifi-hotspot.desktop"))
}

fn autostart_enabled() -> bool {
    autostart_path().is_some_and(|p| p.exists())
}

/// Create or remove the autostart entry. The entry starts the app hidden in the tray.
fn set_autostart(enable: bool) -> Result<(), String> {
    let (uid, gid, home) = desktop_user().ok_or("could not determine the desktop user")?;
    let path = home.join(".config/autostart/wifi-hotspot.desktop");
    if !enable {
        return match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        };
    }

    // Prefer the launcher (it handles pkexec); fall back to this binary.
    let exe = std::env::current_exe().ok();
    let launcher = exe
        .as_ref()
        .and_then(|e| e.parent().map(|d| d.join("wifi-hotspot-launcher")))
        .filter(|p| p.exists())
        .or(exe)
        .ok_or("could not locate the application binary")?;
    let entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Wi-Fi Hotspot\n\
         Comment=Start Wi-Fi Hotspot in the system tray\n\
         Exec={} --hidden\n\
         Icon=network-wireless-hotspot\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        launcher.display()
    );

    // Create missing directories one by one so the ones we create can be handed
    // back to the user (we usually run as root).
    let mut dir = home.clone();
    for part in [".config", "autostart"] {
        dir.push(part);
        if !dir.exists() {
            std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
            let _ = std::os::unix::fs::chown(&dir, Some(uid), Some(gid));
        }
    }
    write_private_file(&path, &entry).map_err(|e| e.to_string())?;
    let _ = std::os::unix::fs::chown(&path, Some(uid), Some(gid));
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared hotspot state, used by both the window and the tray icon (the window's
// UI code does not run while it is hidden, so the tray drives this directly).
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Shared {
    settings: Arc<Mutex<Settings>>,
    modified_conn_uuid: Arc<Mutex<Option<String>>>,
    status_msg: Arc<Mutex<String>>,
    is_running: Arc<Mutex<bool>>,
    connected_devices: Arc<Mutex<Vec<ConnectedDevice>>>,
    blocked_macs: Arc<Mutex<Vec<BlockedMacEntry>>>,
    stop_watchdog: Arc<Mutex<bool>>,
    window_visible: Arc<std::sync::atomic::AtomicBool>,
}

impl Shared {
    fn new(settings: Settings, blocked: Vec<BlockedMacEntry>) -> Self {
        Self {
            settings: Arc::new(Mutex::new(settings)),
            modified_conn_uuid: Arc::new(Mutex::new(None)),
            status_msg: Arc::new(Mutex::new("Ready".to_owned())),
            is_running: Arc::new(Mutex::new(false)),
            connected_devices: Arc::new(Mutex::new(Vec::new())),
            blocked_macs: Arc::new(Mutex::new(blocked)),
            stop_watchdog: Arc::new(Mutex::new(false)),
            window_visible: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    fn set_status(&self, ctx: egui::Context, msg: &str) {
        *self.status_msg.lock().unwrap() = msg.to_string();
        ctx.request_repaint();
    }

    fn show_window(&self, ctx: &egui::Context) {
        self.window_visible.store(true, std::sync::atomic::Ordering::SeqCst);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn hide_window(&self, ctx: &egui::Context) {
        self.window_visible.store(false, std::sync::atomic::Ordering::SeqCst);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        ctx.request_repaint();
    }

    /// Stop the hotspot (waiting for cleanup), save settings and exit the process.
    fn quit(&self, ctx: &egui::Context, socket: Option<&std::path::Path>) -> ! {
        if *self.is_running.lock().unwrap() {
            let _ = self.stop_hotspot(ctx.clone()).join();
        }
        let settings = self.settings.lock().unwrap().clone();
        let blocked = self.blocked_macs.lock().unwrap().clone();
        let _ = save_settings(&settings, &blocked);
        if let Some(p) = socket {
            let _ = std::fs::remove_file(p);
        }
        std::process::exit(0);
    }

    fn start_hotspot(&self, ctx: egui::Context) {
        let settings = self.settings.lock().unwrap().clone();
        let mut running = self.is_running.lock().unwrap();
        *running = true;
        *self.stop_watchdog.lock().unwrap() = false;

        self.set_status(ctx.clone(), "Starting hotspot (hostapd/dnsmasq)...");

        let interface = settings.interface.clone();
        let ssid = settings.ssid.clone();
        let password = settings.password.clone();
        let ap_interface = settings.ap_interface.clone();
        let band_mode = settings.band_mode;
        let custom_channel = settings.custom_channel.clone();
        let auto_resolve_dfs = settings.auto_resolve_dfs;
        let max_connections = settings.max_connections;

        let status_arc = self.status_msg.clone();
        let running_arc = self.is_running.clone();
        let modified_uuid_arc = self.modified_conn_uuid.clone();
        let connected_devices_arc = self.connected_devices.clone();
        let blocked_macs_arc = self.blocked_macs.clone();
        let stop_watchdog_arc = self.stop_watchdog.clone();

        thread::spawn(move || {
            // Stop any leftover instances
            let _ = Command::new("killall").arg("dnsmasq").output();
            let _ = Command::new("killall").arg("hostapd").output();
            let _ = Command::new("ip").args(["link", "set", &ap_interface, "down"]).output();
            let _ = Command::new("iw").args(["dev", &ap_interface, "del"]).output();
            let _ = Command::new("iptables").args(["-t", "nat", "-D", "POSTROUTING", "-o", &interface, "-j", "MASQUERADE"]).output();

            // Detect current Wi-Fi details
            // Re-read live regulatory flags: they can change after association (self-managed regdom).
            let channel_flags = query_channel_flags(&interface);
            let (active_ssid, mut auto_ch, mut auto_mode, active_restricted) =
                HotspotApp::detect_active_wifi_details(&interface, &channel_flags);
            let active_reason =
                channel_restriction(auto_ch, HotspotApp::get_current_freq_mhz(&interface), &channel_flags)
                    .unwrap_or("restricted");

            // Check DFS / no-IR conflict
            if band_mode == BandMode::Auto && active_restricted {
                if auto_resolve_dfs {
                    let candidates = HotspotApp::scan_channels_for_ssid(&active_ssid, &channel_flags);
                    if let Some(target) = candidates.iter().find(|c| !c.is_dfs) {
                        let band_desc = if target.is_5ghz { "5 GHz" } else { "2.4 GHz" };
                        *status_arc.lock().unwrap() = format!(
                            "Channel {} is AP-restricted ({}). Switching Wi-Fi to {} (Ch {}) for '{}'...",
                            auto_ch, active_reason, band_desc, target.channel, active_ssid
                        );
                        ctx.request_repaint();

                        if let Some(uuid) = HotspotApp::get_active_connection_uuid(&interface) {
                            let band_param = if target.is_5ghz { "a" } else { "bg" };
                            if HotspotApp::switch_connection_channel(&uuid, &target.bssid, band_param) {
                                *modified_uuid_arc.lock().unwrap() = Some(uuid.clone());
                                // Wait for connection to settle on new channel
                                for _ in 0..16 {
                                    std::thread::sleep(std::time::Duration::from_millis(500));
                                    let (cur_ch, cur_m) = HotspotApp::get_current_channel_and_mode(&interface);
                                    let cur_freq = HotspotApp::get_current_freq_mhz(&interface);
                                    if cur_ch > 0 && channel_restriction(cur_ch, cur_freq, &channel_flags).is_none() {
                                        auto_ch = cur_ch;
                                        auto_mode = cur_m;
                                        break;
                                    }
                                }
                            } else {
                                *status_arc.lock().unwrap() = format!(
                                    "Error: Channel {} is AP-restricted ({}). Failed to switch to alternative channel {}.",
                                    auto_ch, active_reason, target.channel
                                );
                                *running_arc.lock().unwrap() = false;
                                ctx.request_repaint();
                                return;
                            }
                        }
                    } else {
                        *status_arc.lock().unwrap() = format!(
                            "Error: Channel {} is AP-restricted ({}). No AP-capable channels were found for '{}'.",
                            auto_ch, active_reason, active_ssid
                        );
                        *running_arc.lock().unwrap() = false;
                        ctx.request_repaint();
                        return;
                    }
                } else {
                    *status_arc.lock().unwrap() = format!(
                        "Error: Channel {} is AP-restricted ({}). Enable 'Auto-switch Wi-Fi' or connect on an AP-capable channel.",
                        auto_ch, active_reason
                    );
                    *running_arc.lock().unwrap() = false;
                    ctx.request_repaint();
                    return;
                }
            }

            // Create AP interface using iw
            if !HotspotApp::run_cmd(
                "iw",
                &[
                    "dev",
                    &interface,
                    "interface",
                    "add",
                    &ap_interface,
                    "type",
                    "__ap",
                ],
            ) {
                let err_detail = if !HotspotApp::is_root() {
                    "Administrator (root/pkexec) privileges required to configure wireless interfaces."
                } else {
                    "Failed to create virtual AP interface. Your Wi-Fi adapter or driver may not support concurrent AP+Station mode."
                };
                *status_arc.lock().unwrap() = format!("Error: {}", err_detail);
                *running_arc.lock().unwrap() = false;
                ctx.request_repaint();
                return;
            }

            // Tell NetworkManager to IGNORE this interface
            HotspotApp::run_cmd("nmcli", &["device", "set", &ap_interface, "managed", "no"]);

            // Assign unique MAC address
            HotspotApp::run_cmd("ip", &["link", "set", "dev", &ap_interface, "address", "12:34:56:78:9a:bc"]);

            // Assign IP to AP interface
            HotspotApp::run_cmd("ip", &["addr", "add", "192.168.50.1/24", "broadcast", "192.168.50.255", "dev", &ap_interface]);
            HotspotApp::run_cmd("ip", &["link", "set", &ap_interface, "up"]);

            // Determine Channel and Mode
            let (channel, hw_mode) = match band_mode {
                BandMode::Auto => {
                    let ch = if custom_channel != "Auto" {
                        custom_channel.parse::<u32>().unwrap_or(auto_ch)
                    } else {
                        auto_ch
                    };
                    (ch, auto_mode)
                }
                BandMode::Force2_4GHz | BandMode::Force5GHz => {
                    let five = band_mode == BandMode::Force5GHz;
                    let preferred = if five { 149 } else { 6 };
                    let allowed = allowed_ap_channels(five, &channel_flags);
                    let default_ch = if allowed.contains(&preferred) {
                        preferred
                    } else {
                        allowed.first().copied().unwrap_or(preferred)
                    };
                    let ch = if custom_channel != "Auto" {
                        custom_channel.parse::<u32>().unwrap_or(default_ch)
                    } else {
                        default_ch
                    };
                    (ch, if five { "a" } else { "g" })
                }
            };

            // Reject channels where the regulatory domain forbids AP mode (DFS/radar, no-IR, disabled)
            if let Some(reason) = ap_restriction(channel, &channel_flags) {
                let suggest = |five: bool| {
                    let v = allowed_ap_channels(five, &channel_flags);
                    if v.is_empty() {
                        "none".to_string()
                    } else {
                        v.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(", ")
                    }
                };
                *status_arc.lock().unwrap() = format!(
                    "Error: Channel {} is {} in the current regulatory domain, so hotspot (AP mode) cannot use it. AP-capable channels: 5 GHz [{}], 2.4 GHz [{}].",
                    channel,
                    reason,
                    suggest(true),
                    suggest(false)
                );
                *running_arc.lock().unwrap() = false;
                ctx.request_repaint();
                return;
            }

            // Create hostapd control directory
            let _ = std::fs::create_dir_all("/tmp/rust_hostapd_ctrl");

            // Write initial deny file
            HotspotApp::sync_deny_file(&blocked_macs_arc);

            // Create hostapd.conf with ACL and max connection limit
            let hostapd_conf_path = "/tmp/rust_hostapd.conf";
            let mut hostapd_config = format!(
                "interface={}\n\
                ssid={}\n\
                hw_mode={}\n\
                channel={}\n\
                macaddr_acl=0\n\
                deny_mac_file=/tmp/rust_hostapd.deny\n\
                ctrl_interface=/tmp/rust_hostapd_ctrl\n\
                ctrl_interface_group=0\n\
                max_num_sta={}\n\
                auth_algs=1\n\
                ignore_broadcast_ssid=0\n\
                wpa=2\n\
                wpa_passphrase={}\n\
                wpa_key_mgmt=WPA-PSK\n\
                wpa_pairwise=TKIP\n\
                rsn_pairwise=CCMP\n",
                ap_interface, ssid, hw_mode, channel, max_connections, password
            );
            if hw_mode == "a" {
                hostapd_config.push_str("ieee80211n=1\n");
            }
            std::fs::write(hostapd_conf_path, hostapd_config).expect("Failed to write hostapd.conf");

            // Create dnsmasq.conf configured for universal Linux distribution compatibility
            let dnsmasq_conf_path = "/tmp/rust_dnsmasq.conf";
            let dnsmasq_config = format!(
                "interface={}\n\
                bind-interfaces\n\
                listen-address=192.168.50.1\n\
                except-interface=lo\n\
                port=53\n\
                dhcp-authoritative\n\
                dhcp-leasefile=/tmp/rust_dnsmasq.leases\n\
                domain-needed\n\
                bogus-priv\n\
                dhcp-range=192.168.50.10,192.168.50.250,12h\n\
                dhcp-option=option:dns-server,8.8.8.8,1.1.1.1\n\
                server=8.8.8.8\n\
                server=1.1.1.1\n",
                ap_interface
            );
            std::fs::write(dnsmasq_conf_path, dnsmasq_config).expect("Failed to write dnsmasq.conf");

            // Enable IP forwarding and NAT
            HotspotApp::run_cmd("sysctl", &["-w", "net.ipv4.ip_forward=1"]);
            HotspotApp::run_cmd("iptables", &["-t", "nat", "-A", "POSTROUTING", "-o", &interface, "-j", "MASQUERADE"]);

            // Re-apply firewall DROP rules for currently blocked MACs
            {
                let blocked = blocked_macs_arc.lock().unwrap();
                for b in blocked.iter() {
                    let _ = Command::new("iptables")
                        .args(["-I", "FORWARD", "-i", &ap_interface, "-m", "mac", "--mac-source", &b.mac, "-j", "DROP"])
                        .output();
                    let _ = Command::new("iptables")
                        .args(["-I", "INPUT", "-i", &ap_interface, "-m", "mac", "--mac-source", &b.mac, "-j", "DROP"])
                        .output();
                }
            }

            // Start hostapd capturing log output
            let hostapd_log_path = "/tmp/rust_hostapd.log";
            let log_file = std::fs::File::create(hostapd_log_path).ok();
            let mut cmd = Command::new("hostapd");
            cmd.arg(hostapd_conf_path);
            if let Some(f) = log_file {
                if let Ok(f_err) = f.try_clone() {
                    cmd.stdout(std::process::Stdio::from(f));
                    cmd.stderr(std::process::Stdio::from(f_err));
                }
            }

            let mut hostapd_child = cmd.spawn().expect("Failed to start hostapd");
            Command::new("dnsmasq").args(["-C", dnsmasq_conf_path, "-x", "/tmp/rust_dnsmasq.pid"]).spawn().expect("Failed to start dnsmasq");

            // Wait brief moment to check if hostapd succeeded
            std::thread::sleep(std::time::Duration::from_millis(1000));

            if let Ok(Some(status)) = hostapd_child.try_wait() {
                if !status.success() {
                    let log_content = std::fs::read_to_string(hostapd_log_path).unwrap_or_default();
                    let err_reason = if log_content.contains("not allowed for AP mode") || log_content.contains("NO-IR") || log_content.contains("RADAR") {
                        format!("Channel {} is restricted by regulatory rules (DFS/radar or no-IR). AP mode cannot transmit on it.", channel)
                    } else if log_content.contains("Failed to set beacon parameters") {
                        format!("Channel conflict! Hotspot channel ({}) does not match active Wi-Fi channel ({}). Hardware only supports 1 channel synthesizer.", channel, auto_ch)
                    } else {
                        let last_err = log_content.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("Unknown error");
                        format!("hostapd error: {}", last_err)
                    };

                    *status_arc.lock().unwrap() = format!("Error: {}", err_reason);
                    *running_arc.lock().unwrap() = false;
                    ctx.request_repaint();
                    return;
                }
            }

            *status_arc.lock().unwrap() = format!(
                "Hotspot running successfully! (Mode: {}GHz, Channel: {})",
                if hw_mode == "a" { "5" } else { "2.4" },
                channel
            );
            ctx.request_repaint();

            // -------------------------------------------------------------
            // FAIL-SAFE WATCHDOG THREAD:
            // 1. Live polls connected devices from iw station dump & dnsmasq
            // 2. Detects upstream Wi-Fi / AP / channel switches and auto-resyncs
            // -------------------------------------------------------------
            let watchdog_stop = stop_watchdog_arc.clone();
            let watchdog_iface = interface.clone();
            let watchdog_ap = ap_interface.clone();
            let watchdog_status = status_arc.clone();
            let watchdog_devices = connected_devices_arc.clone();
            let watchdog_ctx = ctx.clone();
            let mut last_station_ch = channel;
            let mut last_station_ssid = active_ssid.clone();

            thread::spawn(move || {
                while !*watchdog_stop.lock().unwrap() {
                    std::thread::sleep(std::time::Duration::from_millis(2000));
                    if *watchdog_stop.lock().unwrap() {
                        break;
                    }

                    // 1. Poll connected devices
                    let devs = HotspotApp::parse_connected_devices(&watchdog_ap);
                    {
                        let mut lock = watchdog_devices.lock().unwrap();
                        *lock = devs;
                    }
                    watchdog_ctx.request_repaint();

                    // 2. Upstream Fail-Safe: Check active Wi-Fi channel & SSID
                    let wd_flags = query_channel_flags(&watchdog_iface);
                    let (cur_ssid, cur_ch, cur_mode, is_dfs) = HotspotApp::detect_active_wifi_details(&watchdog_iface, &wd_flags);
                    if cur_ch > 0 && cur_ch != last_station_ch {
                        // User switched upstream Wi-Fi network or AP!
                        if is_dfs {
                            *watchdog_status.lock().unwrap() = format!(
                                "⚠️ Upstream Wi-Fi switched to '{}' on AP-restricted Channel {} (DFS/no-IR). Hotspot paused to avoid hardware synthesizer conflict.",
                                cur_ssid, cur_ch
                            );
                            watchdog_ctx.request_repaint();
                        } else {
                            *watchdog_status.lock().unwrap() = format!(
                                "Upstream Wi-Fi switched to '{}' (Ch {}). Re-synchronizing hotspot...",
                                cur_ssid, cur_ch
                            );
                            watchdog_ctx.request_repaint();

                            if HotspotApp::resync_hostapd_channel(&watchdog_ap, cur_ch, cur_mode) {
                                last_station_ch = cur_ch;
                                last_station_ssid = cur_ssid.clone();
                                *watchdog_status.lock().unwrap() = format!(
                                    "Hotspot synchronized with '{}' ({}GHz, Ch {})",
                                    cur_ssid,
                                    if cur_mode == "a" { "5" } else { "2.4" },
                                    cur_ch
                                );
                                watchdog_ctx.request_repaint();
                            }
                        }
                    } else if !cur_ssid.is_empty() && cur_ssid != last_station_ssid {
                        last_station_ssid = cur_ssid.clone();
                        *watchdog_status.lock().unwrap() = format!(
                            "Hotspot running (Upstream connected to '{}', Ch {})",
                            cur_ssid, cur_ch
                        );
                        watchdog_ctx.request_repaint();
                    }
                }
            });
        });
    }

    /// Stop the hotspot in the background; join the handle to wait for cleanup.
    fn stop_hotspot(&self, ctx: egui::Context) -> thread::JoinHandle<()> {
        let settings = self.settings.lock().unwrap().clone();
        let mut running = self.is_running.lock().unwrap();
        *running = false;
        *self.stop_watchdog.lock().unwrap() = true;

        self.set_status(ctx.clone(), "Stopping hotspot...");
        let ap_interface = settings.ap_interface.clone();
        let interface = settings.interface.clone();
        let blocked_macs_arc = self.blocked_macs.clone();
        let connected_devices_arc = self.connected_devices.clone();

        let status_arc = self.status_msg.clone();
        let modified_uuid_arc = self.modified_conn_uuid.clone();

        thread::spawn(move || {
            let _ = Command::new("killall").arg("dnsmasq").output();
            let _ = Command::new("killall").arg("hostapd").output();
            let _ = Command::new("ip").args(["link", "set", &ap_interface, "down"]).output();
            let _ = Command::new("iw").args(["dev", &ap_interface, "del"]).output();
            let _ = Command::new("iptables").args(["-t", "nat", "-D", "POSTROUTING", "-o", &interface, "-j", "MASQUERADE"]).output();
            let _ = Command::new("sysctl").args(["-w", "net.ipv4.ip_forward=0"]).output();

            // Clean up any iptables drop rules for blocked macs
            {
                let blocked = blocked_macs_arc.lock().unwrap();
                for b in blocked.iter() {
                    let _ = Command::new("iptables")
                        .args(["-D", "FORWARD", "-i", &ap_interface, "-m", "mac", "--mac-source", &b.mac, "-j", "DROP"])
                        .output();
                    let _ = Command::new("iptables")
                        .args(["-D", "INPUT", "-i", &ap_interface, "-m", "mac", "--mac-source", &b.mac, "-j", "DROP"])
                        .output();
                }
            }

            // Clear connected devices list
            connected_devices_arc.lock().unwrap().clear();

            // Check if we modified connection band for DFS resolution
            let maybe_uuid = modified_uuid_arc.lock().unwrap().take();
            if let Some(uuid) = maybe_uuid {
                let _ = Command::new("nmcli")
                    .args(["connection", "modify", &uuid, "802-11-wireless.bssid", "", "802-11-wireless.band", ""])
                    .status();
                let _ = Command::new("nmcli").args(["connection", "up", &uuid]).status();
                *status_arc.lock().unwrap() = "Hotspot stopped. Wi-Fi restored to Auto.".to_string();
            } else {
                *status_arc.lock().unwrap() = "Hotspot stopped.".to_string();
            }

            ctx.request_repaint();
        })
    }
}

// ---------------------------------------------------------------------------
// System tray icon (StatusNotifierItem over the session D-Bus)
//
// The app normally runs as root (pkexec), but the desktop's session bus only
// accepts connections from the desktop user. So the tray icon lives in a small
// helper process (`wifi-hotspot --tray-helper`) running as that user. It talks
// to the main process over its stdin/stdout, one line per message:
//   main -> helper: "running 0|1", "ssid <name>"
//   helper -> main: "ready" | "unavailable", then "toggle", "show", "start", "stop", "quit"
// ---------------------------------------------------------------------------

struct HelperTray {
    running: bool,
    ssid: String,
    out: Arc<Mutex<std::io::Stdout>>,
}

impl HelperTray {
    fn send(&self, msg: &str) {
        use std::io::Write;
        let mut out = self.out.lock().unwrap();
        let _ = writeln!(out, "{}", msg);
        let _ = out.flush();
    }
}

impl ksni::Tray for HelperTray {
    fn id(&self) -> String {
        "wifi-hotspot".into()
    }

    fn title(&self) -> String {
        "Wi-Fi Hotspot".into()
    }

    fn icon_name(&self) -> String {
        if self.running {
            "network-wireless-hotspot".into()
        } else {
            "network-wireless".into()
        }
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Wi-Fi Hotspot".into(),
            description: if self.running {
                format!("Broadcasting '{}'", self.ssid)
            } else {
                "Hotspot is off".into()
            },
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send("toggle");
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        vec![
            StandardItem {
                label: "Show Window".into(),
                icon_name: "window-new".into(),
                activate: Box::new(|t: &mut Self| t.send("show")),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: if self.running { "Stop Hotspot".into() } else { "Start Hotspot".into() },
                icon_name: if self.running { "media-playback-stop".into() } else { "media-playback-start".into() },
                activate: Box::new(|t: &mut Self| t.send(if t.running { "stop" } else { "start" })),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| t.send("quit")),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Entry point of the unprivileged tray helper. Exits when the main process goes away.
fn run_tray_helper() -> ! {
    use ksni::blocking::TrayMethods;
    use std::io::BufRead;
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let tray = HelperTray { running: false, ssid: String::new(), out: out.clone() };
    let handle = match tray.spawn() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("System tray unavailable: {}", e);
            tray_reply(&out, "unavailable");
            std::process::exit(1);
        }
    };
    tray_reply(&out, "ready");
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if let Some(v) = line.strip_prefix("running ") {
            let running = v.trim() == "1";
            handle.update(|t| t.running = running);
        } else if let Some(v) = line.strip_prefix("ssid ") {
            let ssid = v.to_string();
            handle.update(|t| t.ssid = ssid);
        }
    }
    // stdin closed: the main process exited.
    std::process::exit(0);
}

fn tray_reply(out: &Arc<Mutex<std::io::Stdout>>, msg: &str) {
    use std::io::Write;
    let mut o = out.lock().unwrap();
    let _ = writeln!(o, "{}", msg);
    let _ = o.flush();
}

/// The running tray helper; killed when dropped.
struct TrayLink {
    child: std::process::Child,
}

impl Drop for TrayLink {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start the tray helper as the desktop user. Returns None if it could not show an icon.
fn spawn_tray(
    shared: &Shared,
    ctx_cell: Arc<std::sync::OnceLock<egui::Context>>,
    socket: Option<std::path::PathBuf>,
) -> Option<TrayLink> {
    use std::io::{BufRead, Write};
    use std::os::unix::process::CommandExt;

    let exe = std::env::current_exe().ok()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--tray-helper")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());

    if HotspotApp::is_root() {
        // Drop to the desktop user with a minimal environment pointing at their session bus.
        let (uid, gid, home) = desktop_user().filter(|(uid, _, _)| *uid != 0)?;
        let runtime = format!("/run/user/{}", uid);
        cmd.uid(uid)
            .gid(gid)
            .env_clear()
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}/bus", runtime))
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .current_dir("/");
    }

    let mut child = cmd.spawn().map_err(|e| eprintln!("Could not start tray helper: {}", e)).ok()?;
    let mut stdin = child.stdin.take()?;
    let mut reader = std::io::BufReader::new(child.stdout.take()?);
    let mut link = TrayLink { child };

    // Wait for the helper to report whether the icon was registered.
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 || first.trim() != "ready" {
        drop(link);
        return None;
    }

    // Main -> helper: hotspot state, refreshed when it changes.
    let state = shared.clone();
    thread::spawn(move || {
        let mut last: Option<(bool, String)> = None;
        loop {
            let now = (
                *state.is_running.lock().unwrap(),
                state.settings.lock().unwrap().ssid.clone(),
            );
            if last.as_ref() != Some(&now) {
                let msg = format!("ssid {}\nrunning {}\n", now.1.replace('\n', " "), if now.0 { 1 } else { 0 });
                if stdin.write_all(msg.as_bytes()).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
                last = Some(now);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });

    // Helper -> main: menu actions.
    let actions = shared.clone();
    thread::spawn(move || {
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Some(ctx) = ctx_cell.get().cloned() else { continue };
            match line.trim() {
                "show" => actions.show_window(&ctx),
                "toggle" => {
                    if actions.window_visible.load(std::sync::atomic::Ordering::SeqCst) {
                        actions.hide_window(&ctx);
                    } else {
                        actions.show_window(&ctx);
                    }
                }
                "start" => {
                    if !*actions.is_running.lock().unwrap() {
                        actions.start_hotspot(ctx);
                    }
                }
                "stop" => {
                    if *actions.is_running.lock().unwrap() {
                        let _ = actions.stop_hotspot(ctx);
                    }
                }
                "quit" => actions.quit(&ctx, socket.as_deref()),
                _ => {}
            }
        }
        // Helper died: make sure the window is reachable again.
        if let Some(ctx) = ctx_cell.get() {
            actions.show_window(ctx);
        }
    });

    // Keep the child handle alive (for kill on drop) without the moved pipes.
    link.child.stdin = None;
    Some(link)
}

struct HotspotApp {
    settings: Settings,
    shared: Shared,
    tray_available: bool,
    autostart: bool,
    autostart_error: Option<String>,
    available_interfaces: Vec<String>,
    show_password: bool,
    manual_block_mac: String,
    active_ssid: String,
    active_channel: u32,
    active_freq_mhz: u32,
    active_mode: &'static str,
    available_network_channels: Vec<AvailableChannel>,
    channel_flags: ChannelMap,
    driver_name: String,
    /// What was last written to disk, to save only on change.
    saved: (Settings, Vec<BlockedMacEntry>),
    /// Launched with --hidden: keep the window hidden (eframe shows it after the first frame).
    start_hidden: bool,
    frames: u32,
}

impl HotspotApp {
    fn new(shared: Shared, tray_available: bool) -> Self {
        let mut settings = shared.settings.lock().unwrap().clone();
        let saved = (settings.clone(), shared.blocked_macs.lock().unwrap().clone());

        let detected = Self::detect_wireless_interfaces();
        if !detected.contains(&settings.interface) {
            settings.interface = detected.first().cloned().unwrap_or_else(|| "wlan0".to_string());
        }
        let iface = settings.interface.clone();
        *shared.settings.lock().unwrap() = settings.clone();

        let driver_name = Self::detect_driver_name(&iface);
        let channel_flags = query_channel_flags(&iface);
        let active_freq = Self::get_current_freq_mhz(&iface);
        let (ssid, ch, mode, _) = Self::detect_active_wifi_details(&iface, &channel_flags);
        let network_channels = if !ssid.is_empty() {
            Self::scan_channels_for_ssid(&ssid, &channel_flags)
        } else {
            Vec::new()
        };

        Self {
            settings,
            shared,
            tray_available,
            autostart: autostart_enabled(),
            autostart_error: None,
            available_interfaces: detected,
            show_password: false,
            manual_block_mac: String::new(),
            active_ssid: ssid,
            active_channel: ch,
            active_freq_mhz: active_freq,
            active_mode: mode,
            available_network_channels: network_channels,
            channel_flags,
            driver_name,
            saved,
            start_hidden: false,
            frames: 0,
        }
    }

    /// Publish UI edits to the shared state and persist them when anything changed.
    fn sync_and_persist(&mut self) {
        let blocked = self.shared.blocked_macs.lock().unwrap().clone();
        if self.saved.0 == self.settings && self.saved.1 == blocked {
            return;
        }
        *self.shared.settings.lock().unwrap() = self.settings.clone();
        if let Err(e) = save_settings(&self.settings, &blocked) {
            eprintln!("Could not save settings to {}: {}", config_path().display(), e);
        }
        self.saved = (self.settings.clone(), blocked);
    }
}

impl eframe::App for HotspotApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Autostart launches with --hidden: eframe shows the window after its first
        // frame, so keep hiding it until that sticks (ui() stops running once hidden).
        if self.start_hidden {
            self.frames += 1;
            if self.frames <= 5 {
                self.shared.hide_window(&ctx);
            } else {
                self.start_hidden = false;
            }
        }

        // Closing the window keeps the app (and hotspot) running in the tray.
        if ctx.input(|i| i.viewport().close_requested())
            && self.tray_available
            && self.settings.close_to_tray
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.shared.hide_window(&ctx);
        }

        let is_running = *self.shared.is_running.lock().unwrap();
        let status = self.shared.status_msg.lock().unwrap().clone();

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 1. Header with Title and Status Pill
                ui.horizontal(|ui| {
                    ui.heading("Wi-Fi Hotspot");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_running {
                            ui.label(
                                egui::RichText::new("● ACTIVE")
                                    .color(egui::Color32::from_rgb(46, 204, 113))
                                    .strong(),
                            );
                        } else if status.starts_with("Error") {
                            ui.label(
                                egui::RichText::new("● ERROR")
                                    .color(egui::Color32::from_rgb(231, 76, 60))
                                    .strong(),
                            );
                        } else {
                            ui.label(
                                egui::RichText::new("● READY")
                                    .color(egui::Color32::from_rgb(149, 165, 166)),
                            );
                        }
                    });
                });
                ui.separator();
                ui.add_space(6.0);

                // 2. Simple Primary View: SSID and Password
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.add_space(2.0);

                    ui.label(egui::RichText::new("Hotspot Name (SSID)").strong());
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.ssid)
                            .hint_text("Enter hotspot name")
                            .margin(egui::vec2(8.0, 6.0))
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Password").strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let eye_text = if self.show_password { "👁 Hide" } else { "👁 Show" };
                            if ui.small_button(eye_text).clicked() {
                                self.show_password = !self.show_password;
                            }
                        });
                    });

                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.password)
                            .password(!self.show_password)
                            .hint_text("At least 8 characters")
                            .margin(egui::vec2(8.0, 6.0))
                            .desired_width(f32::INFINITY),
                    );

                    ui.add_space(2.0);
                });

                ui.add_space(8.0);

                // 3. Prominent Start/Stop Hotspot Button
                let btn_height = 42.0;
                if !is_running {
                    let start_btn = egui::Button::new(
                        egui::RichText::new("▶  Start Hotspot")
                            .size(16.0)
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(39, 174, 96))
                    .corner_radius(6.0);

                    if ui.add_sized([ui.available_width(), btn_height], start_btn).clicked() {
                        self.shared.start_hotspot(ctx.clone());
                    }
                } else {
                    let stop_btn = egui::Button::new(
                        egui::RichText::new("⏹  Stop Hotspot")
                            .size(16.0)
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(192, 57, 43))
                    .corner_radius(6.0);

                    if ui.add_sized([ui.available_width(), btn_height], stop_btn).clicked() {
                        let _ = self.shared.stop_hotspot(ctx.clone());
                    }
                }

                ui.add_space(6.0);

                // 4. Status Notification Box
                let status_color = if status.starts_with("Error") {
                    egui::Color32::from_rgb(231, 76, 60)
                } else if status.starts_with("Hotspot running") || status.contains("synchronized") {
                    egui::Color32::from_rgb(46, 204, 113)
                } else {
                    egui::Color32::from_rgb(241, 196, 15)
                };

                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new("Status:").strong());
                    ui.label(egui::RichText::new(&status).color(status_color));
                });

                let has_modified_uuid = self.shared.modified_conn_uuid.lock().unwrap().is_some();
                if has_modified_uuid && !is_running {
                    ui.add_space(4.0);
                    if ui.button("🔄 Restore Wi-Fi Connection to Auto")
                        .on_hover_text("Restore Wi-Fi connection band settings back to default Auto")
                        .clicked()
                    {
                        self.restore_wifi_connection(ctx.clone());
                    }
                }

                // 5. LIVE CONNECTED DEVICES (Shown when hotspot is running)
                if is_running {
                    ui.add_space(8.0);
                    let devices = self.shared.connected_devices.lock().unwrap().clone();
                    ui.group(|ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "📱 Connected Devices ({}/{})",
                                    devices.len(),
                                    self.settings.max_connections
                                ))
                                .strong(),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("🔄").on_hover_text("Refresh device list").clicked() {
                                    let devs = Self::parse_connected_devices(&self.settings.ap_interface);
                                    *self.shared.connected_devices.lock().unwrap() = devs;
                                }
                            });
                        });
                        ui.separator();

                        if devices.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new("No devices currently connected")
                                        .italics()
                                        .color(egui::Color32::GRAY),
                                );
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Broadcasting '{}'. Clients will appear here when connected.",
                                        self.settings.ssid
                                    ))
                                    .small()
                                    .color(egui::Color32::GRAY),
                                );
                                ui.add_space(4.0);
                            });
                        } else {
                            for dev in &devices {
                                ui.group(|ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.horizontal(|ui| {
                                                ui.label(egui::RichText::new(&dev.hostname).strong());
                                                ui.label(
                                                    egui::RichText::new(format!("({})", dev.ip))
                                                        .color(egui::Color32::from_rgb(100, 180, 255)),
                                                );
                                            });
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(&dev.mac)
                                                        .small()
                                                        .color(egui::Color32::GRAY),
                                                );
                                                let signal_color = if dev.signal_dbm > -60 {
                                                    egui::Color32::GREEN
                                                } else if dev.signal_dbm > -75 {
                                                    egui::Color32::YELLOW
                                                } else {
                                                    egui::Color32::RED
                                                };
                                                ui.label(
                                                    egui::RichText::new(format!("📶 {} dBm", dev.signal_dbm))
                                                        .small()
                                                        .color(signal_color),
                                                );
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "↑ {}  ↓ {}",
                                                        Self::format_bytes(dev.tx_bytes),
                                                        Self::format_bytes(dev.rx_bytes)
                                                    ))
                                                    .small()
                                                    .color(egui::Color32::GRAY),
                                                );
                                            });
                                        });

                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            let block_btn = egui::Button::new(
                                                egui::RichText::new("🚫 Block")
                                                    .size(12.0)
                                                    .color(egui::Color32::WHITE),
                                            )
                                            .fill(egui::Color32::from_rgb(192, 57, 43))
                                            .corner_radius(4.0);

                                            if ui
                                                .add(block_btn)
                                                .on_hover_text("Immediately kick and permanently ban this device")
                                                .clicked()
                                            {
                                                Self::block_device(
                                                    &dev.mac,
                                                    &dev.hostname,
                                                    &self.settings.ap_interface,
                                                    &self.shared.blocked_macs,
                                                );
                                                let devs = Self::parse_connected_devices(&self.settings.ap_interface);
                                                *self.shared.connected_devices.lock().unwrap() = devs;
                                            }
                                        });
                                    });
                                });
                            }
                        }
                    });
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                // 6. Application behaviour: tray and autostart
                ui.label(egui::RichText::new("Application").strong());
                ui.add_enabled(
                    self.tray_available,
                    egui::Checkbox::new(
                        &mut self.settings.close_to_tray,
                        "Keep running in the system tray when the window is closed",
                    ),
                )
                .on_hover_text(
                    "Closing the window hides it; the hotspot keeps running. Use the tray icon to reopen or quit.",
                )
                .on_disabled_hover_text(
                    "No system tray was found (StatusNotifierItem host), so closing the window quits the app.",
                );

                let mut autostart = self.autostart;
                if ui
                    .checkbox(&mut autostart, "Start automatically when I log in")
                    .on_hover_text(
                        "Adds an entry to ~/.config/autostart. The app starts hidden in the tray; you may be asked for your password at login.",
                    )
                    .changed()
                {
                    match set_autostart(autostart) {
                        Ok(()) => {
                            self.autostart = autostart;
                            self.autostart_error = None;
                        }
                        Err(e) => self.autostart_error = Some(e),
                    }
                }
                if let Some(err) = &self.autostart_error {
                    ui.label(
                        egui::RichText::new(format!("Could not change autostart: {}", err))
                            .small()
                            .color(egui::Color32::from_rgb(231, 76, 60)),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                // 7. Collapsible Advanced Settings & Diagnostics
                egui::CollapsingHeader::new(egui::RichText::new("⚙ Advanced Settings & Security").strong())
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add_space(4.0);

                        // Hotspot Capacity (Max Connections)
                        ui.horizontal(|ui| {
                            ui.label("Max Connections Limit:");
                            ui.add(egui::Slider::new(&mut self.settings.max_connections, 1..=32).text("clients"));
                        });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Blocked Devices Section
                        let blocked = self.shared.blocked_macs.lock().unwrap().clone();
                        ui.label(egui::RichText::new(format!("🚫 Blocked Devices ({})", blocked.len())).strong());
                        ui.group(|ui| {
                            ui.set_width(ui.available_width());
                            if blocked.is_empty() {
                                ui.label(
                                    egui::RichText::new("No devices are currently blocked.")
                                        .italics()
                                        .color(egui::Color32::GRAY),
                                );
                            } else {
                                for b in &blocked {
                                    ui.horizontal(|ui| {
                                        ui.label(egui::RichText::new(&b.mac).strong());
                                        if !b.hostname.is_empty() {
                                            ui.label(
                                                egui::RichText::new(format!("({})", b.hostname))
                                                    .color(egui::Color32::GRAY),
                                            );
                                        }
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.button("✅ Unblock").clicked() {
                                                Self::unblock_device(&b.mac, &self.settings.ap_interface, &self.shared.blocked_macs);
                                            }
                                        });
                                    });
                                }
                            }

                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label("Block by MAC:");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.manual_block_mac)
                                        .hint_text("aa:bb:cc:dd:ee:ff")
                                        .desired_width(140.0),
                                );
                                if ui.button("🚫 Ban MAC").clicked() {
                                    if !self.manual_block_mac.trim().is_empty() {
                                        Self::block_device(
                                            &self.manual_block_mac,
                                            "Manual Entry",
                                            &self.settings.ap_interface,
                                            &self.shared.blocked_macs,
                                        );
                                        self.manual_block_mac.clear();
                                    }
                                }
                            });
                        });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Network Interface Selector
                        ui.horizontal(|ui| {
                            ui.label("Wi-Fi Interface:");
                            let prev_iface = self.settings.interface.clone();
                            egui::ComboBox::from_id_salt("iface_combo")
                                .selected_text(&self.settings.interface)
                                .show_ui(ui, |ui| {
                                    for iface in &self.available_interfaces {
                                        ui.selectable_value(&mut self.settings.interface, iface.clone(), iface);
                                    }
                                });
                            if self.settings.interface != prev_iface {
                                self.refresh_wifi_info();
                            }
                            if ui.button("🔄").on_hover_text("Refresh interfaces & connection details").clicked() {
                                self.available_interfaces = Self::detect_wireless_interfaces();
                                if let Some(first) = self.available_interfaces.first() {
                                    self.settings.interface = first.clone();
                                }
                                self.refresh_wifi_info();
                            }
                        });

                        // Virtual AP interface name
                        ui.horizontal(|ui| {
                            ui.label("AP Virtual Interface:");
                            ui.text_edit_singleline(&mut self.settings.ap_interface);
                        });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Frequency Band Selector
                        ui.label(egui::RichText::new("Frequency Band:").strong());
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.settings.band_mode, BandMode::Auto, "Auto (Match Wi-Fi)");
                            ui.selectable_value(&mut self.settings.band_mode, BandMode::Force2_4GHz, "2.4 GHz");
                            ui.selectable_value(&mut self.settings.band_mode, BandMode::Force5GHz, "5 GHz");
                        });

                        ui.add_space(4.0);

                        // Channel Selection
                        ui.horizontal(|ui| {
                            ui.label("Channel:");
                            egui::ComboBox::from_id_salt("channel_combo")
                                .selected_text(&self.settings.custom_channel)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.settings.custom_channel, "Auto".to_string(), "Auto");
                                    match self.settings.band_mode {
                                        BandMode::Force2_4GHz | BandMode::Force5GHz => {
                                            let five = self.settings.band_mode == BandMode::Force5GHz;
                                            let band = if five { "5 GHz" } else { "2.4 GHz" };
                                            let chans = allowed_ap_channels(five, &self.channel_flags);
                                            if chans.is_empty() {
                                                ui.label(format!("No AP-capable {} channels in current regulatory domain", band));
                                            }
                                            for ch in chans {
                                                ui.selectable_value(
                                                    &mut self.settings.custom_channel,
                                                    ch.to_string(),
                                                    format!("Channel {} ({})", ch, band),
                                                );
                                            }
                                            // Show restricted channels greyed out so users know why they're missing.
                                            let restricted: Vec<(u32, &'static str)> = self
                                                .channel_flags
                                                .keys()
                                                .copied()
                                                .filter(|c| is_5ghz_channel(*c) == five)
                                                .filter_map(|c| ap_restriction(c, &self.channel_flags).map(|r| (c, r)))
                                                .collect();
                                            for (ch, reason) in restricted {
                                                ui.add_enabled(
                                                    false,
                                                    egui::Button::new(format!("Channel {} — {}", ch, reason)).frame(false),
                                                );
                                            }
                                        }
                                        BandMode::Auto => {
                                            ui.label("Managed automatically to match Wi-Fi");
                                        }
                                    }
                                });
                        });

                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.settings.auto_resolve_dfs,
                            "Auto-switch Wi-Fi when active channel is AP-restricted (DFS / no-IR)",
                        )
                        .on_hover_text(
                            "If connected Wi-Fi is on a channel where AP mode is not allowed (radar/DFS or no-IR, as reported by the kernel's regulatory data), automatically switch to an AP-capable channel for the hotspot.",
                        );

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Live Active Connection Diagnostics
                        let restriction = if self.active_channel > 0 {
                            channel_restriction(self.active_channel, self.active_freq_mhz, &self.channel_flags)
                        } else {
                            None
                        };
                        let is_dfs = restriction.is_some();
                        ui.label(egui::RichText::new("Live Wi-Fi Connection Details:").strong());
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.label("Connected Network:");
                                if self.active_ssid.is_empty() {
                                    ui.label(egui::RichText::new("Not connected").italics().color(egui::Color32::GRAY));
                                } else {
                                    let band_label = if is_6ghz_freq(self.active_freq_mhz) {
                                        "6 GHz"
                                    } else if self.active_mode == "a" {
                                        "5 GHz"
                                    } else {
                                        "2.4 GHz"
                                    };
                                    ui.label(egui::RichText::new(format!(
                                        "{} (Ch {}, {})",
                                        self.active_ssid, self.active_channel, band_label
                                    )).strong());

                                    if is_dfs {
                                        ui.label(
                                            egui::RichText::new(format!("⚠️ AP Restricted ({})", restriction.unwrap_or("")))
                                                .color(egui::Color32::from_rgb(255, 175, 50))
                                                .strong(),
                                        );
                                    } else {
                                        ui.label(egui::RichText::new("✓ AP Compatible").color(egui::Color32::GREEN));
                                    }
                                }
                            });

                            if is_dfs {
                                ui.add_space(2.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Channel {} is {} in the current regulatory domain. AP mode cannot beacon on this channel.",
                                        self.active_channel,
                                        restriction.unwrap_or("restricted")
                                    ))
                                    .small()
                                    .color(egui::Color32::from_rgb(255, 190, 80)),
                                );

                                if !self.available_network_channels.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(egui::RichText::new("Channels found for network:").small());
                                        for ch_opt in &self.available_network_channels {
                                            if ch_opt.is_dfs {
                                                ui.label(
                                                    egui::RichText::new(format!("Ch {} (restricted)", ch_opt.channel))
                                                        .small()
                                                        .color(egui::Color32::GRAY),
                                                );
                                            } else if ch_opt.is_5ghz {
                                                ui.label(
                                                    egui::RichText::new(format!("Ch {} (5G ✓)", ch_opt.channel))
                                                        .small()
                                                        .color(egui::Color32::LIGHT_GREEN)
                                                        .strong(),
                                                );
                                            } else {
                                                ui.label(
                                                    egui::RichText::new(format!("Ch {} (2.4G ✓)", ch_opt.channel))
                                                        .small()
                                                        .color(egui::Color32::LIGHT_BLUE)
                                                        .strong(),
                                                );
                                            }
                                        }
                                    });
                                }
                            }
                        });

                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);

                        // Hardware & Concurrency Information
                        ui.label(egui::RichText::new("Hardware & Driver Diagnostics:").strong());
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.label("Kernel Driver:");
                                ui.label(egui::RichText::new(&self.driver_name).strong());
                            });

                            let hw_desc = match self.driver_name.as_str() {
                                "iwlwifi" => "Intel Wireless (Single Synthesizer: Hotspot must match Wi-Fi channel; DFS AP mode blocked by firmware)",
                                d if d.starts_with("rtw") || d.starts_with("rtl") => "Realtek Wireless (AP concurrency varies by chipset/driver model)",
                                d if d.starts_with("mt7") => "MediaTek Wireless (Concurrent AP/STA mode supported in modern kernels)",
                                d if d.starts_with("ath") => "Qualcomm Atheros (Virtual interface and AP mode supported)",
                                d if d.starts_with("brcm") || d == "wl" => "Broadcom Wireless (Proprietary wl driver does not support virtual AP)",
                                _ => "Standard Linux nl80211 wireless device",
                            };

                            ui.label(
                                egui::RichText::new(hw_desc)
                                    .small()
                                    .color(egui::Color32::GRAY),
                            );
                        });

                        ui.add_space(4.0);
                    });

                ui.add_space(8.0);
            });

        self.sync_and_persist();
    }
}

impl HotspotApp {
    fn set_status(&self, ctx: egui::Context, msg: &str) {
        self.shared.set_status(ctx, msg);
    }

    fn format_bytes(bytes: u64) -> String {
        if bytes >= 1024 * 1024 * 1024 {
            format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
        } else if bytes >= 1024 * 1024 {
            format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
        } else if bytes >= 1024 {
            format!("{:.1} KB", bytes as f64 / 1024.0)
        } else {
            format!("{} B", bytes)
        }
    }

    fn simple_timestamp() -> String {
        if let Ok(duration) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            let secs = duration.as_secs();
            let hours = (secs / 3600) % 24;
            let mins = (secs / 60) % 60;
            let s = secs % 60;
            format!("{:02}:{:02}:{:02} UTC", hours, mins, s)
        } else {
            "Banned".to_string()
        }
    }

    fn detect_driver_name(interface: &str) -> String {
        let path = format!("/sys/class/net/{}/device/driver", interface);
        if let Ok(link) = std::fs::read_link(&path) {
            if let Some(file_name) = link.file_name() {
                return file_name.to_string_lossy().to_string();
            }
        }
        "Unknown".to_string()
    }

    fn is_root() -> bool {
        Command::new("id")
            .arg("-u")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
            .unwrap_or(false)
    }

    fn refresh_wifi_info(&mut self) {
        self.driver_name = Self::detect_driver_name(&self.settings.interface);
        self.channel_flags = query_channel_flags(&self.settings.interface);
        let (ssid, ch, mode, _) = Self::detect_active_wifi_details(&self.settings.interface, &self.channel_flags);
        self.active_ssid = ssid.clone();
        self.active_channel = ch;
        self.active_freq_mhz = Self::get_current_freq_mhz(&self.settings.interface);
        self.active_mode = mode;
        self.available_network_channels = if !ssid.is_empty() {
            Self::scan_channels_for_ssid(&ssid, &self.channel_flags)
        } else {
            Vec::new()
        };
    }

    fn run_cmd(cmd: &str, args: &[&str]) -> bool {
        let output = Command::new(cmd).args(args).output();
        if let Ok(out) = output {
            out.status.success()
        } else {
            false
        }
    }

    fn detect_wireless_interfaces() -> Vec<String> {
        let mut ifaces = Vec::new();
        let output = Command::new("iw").arg("dev").output();
        if let Ok(out) = output {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with("Interface ") {
                    let name = line["Interface ".len()..].trim();
                    if !name.starts_with("ap") && !name.starts_with("p2p") {
                        ifaces.push(name.to_string());
                    }
                }
            }
        }
        if ifaces.is_empty() {
            ifaces.push("wlan0".to_string());
        }
        ifaces
    }

    fn get_current_channel_and_mode(interface: &str) -> (u32, &'static str) {
        let output = Command::new("iw").args(["dev", interface, "info"]).output();
        if let Ok(out) = output {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if line.contains("channel") {
                    let parts: Vec<&str> = line.trim().split_whitespace().collect();
                    if parts.len() >= 2 {
                        if let Ok(ch) = parts[1].parse::<u32>() {
                            let mode = if ch > 14 { "a" } else { "g" };
                            return (ch, mode);
                        }
                    }
                }
            }
        }
        (6, "g")
    }

    /// Frequency (MHz) of the station's current channel, from `iw dev <if> info`
    /// ("channel 36 (5180 MHz), width: ..."). 0 if unknown.
    fn get_current_freq_mhz(interface: &str) -> u32 {
        let Ok(out) = Command::new("iw").args(["dev", interface, "info"]).output() else {
            return 0;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("channel ") {
                if let Some(open) = line.find('(') {
                    let freq = line[open + 1..]
                        .split_whitespace()
                        .next()
                        .and_then(|f| f.parse::<f32>().ok())
                        .unwrap_or(0.0);
                    return freq as u32;
                }
            }
        }
        0
    }

    fn detect_active_wifi_details(interface: &str, flags: &ChannelMap) -> (String, u32, &'static str, bool) {
        let (ch, mode) = Self::get_current_channel_and_mode(interface);
        let mut ssid = String::new();
        let output = Command::new("iw").args(["dev", interface, "link"]).output();
        if let Ok(out) = output {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let line = line.trim();
                if line.starts_with("SSID: ") {
                    ssid = line["SSID: ".len()..].trim().to_string();
                    break;
                }
            }
        }
        let freq = Self::get_current_freq_mhz(interface);
        let is_restricted = ch > 0 && channel_restriction(ch, freq, flags).is_some();
        (ssid, ch, mode, is_restricted)
    }

    fn scan_channels_for_ssid(target_ssid: &str, flags: &ChannelMap) -> Vec<AvailableChannel> {
        let mut results = Vec::new();
        let output = Command::new("nmcli")
            .args(["-t", "-f", "BSSID,SSID,CHAN,FREQ", "dev", "wifi", "list"])
            .output();

        if let Ok(out) = output {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let last_parts: Vec<&str> = line.rsplitn(4, ':').collect();
                if last_parts.len() == 4 {
                    let bssid = last_parts[3].replace('\\', "");
                    let ssid = last_parts[2].to_string();
                    let chan_str = last_parts[1];
                    let freq_str = last_parts[0];

                    if ssid == target_ssid {
                        if let Ok(ch) = chan_str.trim().parse::<u32>() {
                            let freq = freq_str
                                .trim()
                                .split_whitespace()
                                .next()
                                .and_then(|f| f.parse::<u32>().ok())
                                .unwrap_or(0);

                            if !results
                                .iter()
                                .any(|c: &AvailableChannel| c.channel == ch && is_6ghz_freq(c.freq_mhz) == is_6ghz_freq(freq))
                            {
                                results.push(AvailableChannel {
                                    channel: ch,
                                    freq_mhz: freq,
                                    is_5ghz: is_5ghz_channel(ch) && !is_6ghz_freq(freq),
                                    is_dfs: channel_restriction(ch, freq, flags).is_some(),
                                    bssid,
                                    ssid: ssid.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // Sort prioritizing AP-capable 5GHz, then AP-capable 2.4GHz, then restricted
        results.sort_by_key(|c| {
            if c.is_dfs {
                2
            } else if c.is_5ghz {
                0
            } else {
                1
            }
        });
        results
    }

    fn get_active_connection_uuid(interface: &str) -> Option<String> {
        let output = Command::new("nmcli")
            .args(["-t", "-f", "DEVICE,UUID", "con", "show", "--active"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 2 && parts[0] == interface {
                return Some(parts[1].trim().to_string());
            }
        }
        None
    }

    fn switch_connection_channel(uuid: &str, bssid: &str, band: &str) -> bool {
        let mut args = vec!["connection", "modify", uuid];
        if !bssid.is_empty() {
            args.extend_from_slice(&["802-11-wireless.bssid", bssid]);
        }
        if !band.is_empty() {
            args.extend_from_slice(&["802-11-wireless.band", band]);
        }
        let mod_ok = Command::new("nmcli").args(&args).status().map(|s| s.success()).unwrap_or(false);
        if mod_ok {
            let up_ok = Command::new("nmcli").args(["connection", "up", uuid]).status().map(|s| s.success()).unwrap_or(false);
            return up_ok;
        }
        false
    }

    fn restore_wifi_connection(&mut self, ctx: egui::Context) {
        let maybe_uuid = self.shared.modified_conn_uuid.lock().unwrap().clone();
        if let Some(uuid) = maybe_uuid {
            self.set_status(ctx.clone(), "Restoring Wi-Fi to Auto (allowing 5GHz)...");
            let _ = Command::new("nmcli")
                .args(["connection", "modify", &uuid, "802-11-wireless.bssid", "", "802-11-wireless.band", ""])
                .status();
            let _ = Command::new("nmcli").args(["connection", "up", &uuid]).status();
            *self.shared.modified_conn_uuid.lock().unwrap() = None;
            self.refresh_wifi_info();
            self.set_status(ctx.clone(), "Wi-Fi restored to Auto.");
        }
    }

    fn parse_connected_devices(ap_interface: &str) -> Vec<ConnectedDevice> {
        let mut devices_map: HashMap<String, ConnectedDevice> = HashMap::new();

        // 1. Read DHCP leases from /tmp/rust_dnsmasq.leases
        if let Ok(content) = std::fs::read_to_string("/tmp/rust_dnsmasq.leases") {
            for line in content.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 4 {
                    let mac = parts[1].to_lowercase();
                    let ip = parts[2].to_string();
                    let hostname = if parts[3] == "*" || parts[3].is_empty() {
                        format!("Device ({})", ip)
                    } else {
                        parts[3].to_string()
                    };
                    devices_map.insert(
                        mac.clone(),
                        ConnectedDevice {
                            mac,
                            ip,
                            hostname,
                            signal_dbm: -99,
                            rx_bytes: 0,
                            tx_bytes: 0,
                            connected_time_sec: 0,
                        },
                    );
                }
            }
        }

        // 2. Parse Layer 2 stations from `iw dev <ap_interface> station dump`
        let output = Command::new("iw")
            .args(["dev", ap_interface, "station", "dump"])
            .output();

        if let Ok(out) = output {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut cur_mac = String::new();
            let mut cur_signal = -99;
            let mut cur_rx = 0;
            let mut cur_tx = 0;
            let mut cur_time = 0;

            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("Station ") {
                    if !cur_mac.is_empty() {
                        let entry = devices_map.entry(cur_mac.clone()).or_insert_with(|| ConnectedDevice {
                            mac: cur_mac.clone(),
                            ip: "Connecting...".to_string(),
                            hostname: format!("Client ({})", cur_mac),
                            signal_dbm: cur_signal,
                            rx_bytes: cur_rx,
                            tx_bytes: cur_tx,
                            connected_time_sec: cur_time,
                        });
                        entry.signal_dbm = cur_signal;
                        entry.rx_bytes = cur_rx;
                        entry.tx_bytes = cur_tx;
                        entry.connected_time_sec = cur_time;
                    }
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 2 {
                        cur_mac = parts[1].to_lowercase();
                    } else {
                        cur_mac.clear();
                    }
                    cur_signal = -99;
                    cur_rx = 0;
                    cur_tx = 0;
                    cur_time = 0;
                } else if trimmed.starts_with("signal:") {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 2 {
                        if let Ok(s) = parts[1].parse::<i32>() {
                            cur_signal = s;
                        }
                    }
                } else if trimmed.starts_with("rx bytes:") {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 3 {
                        if let Ok(b) = parts[2].parse::<u64>() {
                            cur_rx = b;
                        }
                    }
                } else if trimmed.starts_with("tx bytes:") {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 3 {
                        if let Ok(b) = parts[2].parse::<u64>() {
                            cur_tx = b;
                        }
                    }
                } else if trimmed.starts_with("connected time:") {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if parts.len() >= 3 {
                        if let Ok(t) = parts[2].parse::<u64>() {
                            cur_time = t;
                        }
                    }
                }
            }

            if !cur_mac.is_empty() {
                let entry = devices_map.entry(cur_mac.clone()).or_insert_with(|| ConnectedDevice {
                    mac: cur_mac.clone(),
                    ip: "Connecting...".to_string(),
                    hostname: format!("Client ({})", cur_mac),
                    signal_dbm: cur_signal,
                    rx_bytes: cur_rx,
                    tx_bytes: cur_tx,
                    connected_time_sec: cur_time,
                });
                entry.signal_dbm = cur_signal;
                entry.rx_bytes = cur_rx;
                entry.tx_bytes = cur_tx;
                entry.connected_time_sec = cur_time;
            }
        }

        let mut list: Vec<ConnectedDevice> = devices_map
            .into_values()
            .filter(|d| d.signal_dbm > -99 || d.connected_time_sec > 0)
            .collect();
        list.sort_by(|a, b| a.hostname.cmp(&b.hostname));
        list
    }

    fn sync_deny_file(blocked_macs: &Arc<Mutex<Vec<BlockedMacEntry>>>) {
        let list = blocked_macs.lock().unwrap();
        let mut lines = String::new();
        for item in list.iter() {
            lines.push_str(&item.mac);
            lines.push('\n');
        }
        let _ = std::fs::write("/tmp/rust_hostapd.deny", lines);
    }

    fn block_device(
        mac: &str,
        hostname: &str,
        ap_interface: &str,
        blocked_macs: &Arc<Mutex<Vec<BlockedMacEntry>>>,
    ) {
        let clean_mac = mac.trim().to_lowercase();
        if clean_mac.is_empty() {
            return;
        }

        {
            let mut list = blocked_macs.lock().unwrap();
            if !list.iter().any(|b| b.mac.to_lowercase() == clean_mac) {
                list.push(BlockedMacEntry {
                    mac: clean_mac.clone(),
                    hostname: hostname.to_string(),
                    blocked_at: Self::simple_timestamp(),
                });
            }
        }

        Self::sync_deny_file(blocked_macs);

        // Immediate layer 2 deauthentication via hostapd_cli
        let _ = Command::new("hostapd_cli")
            .args([
                "-p",
                "/tmp/rust_hostapd_ctrl",
                "-i",
                ap_interface,
                "deauthenticate",
                &clean_mac,
            ])
            .output();

        // Immediate layer 3 packet drop via iptables
        let _ = Command::new("iptables")
            .args([
                "-I", "FORWARD", "-i", ap_interface, "-m", "mac", "--mac-source", &clean_mac, "-j", "DROP",
            ])
            .output();
        let _ = Command::new("iptables")
            .args([
                "-I", "INPUT", "-i", ap_interface, "-m", "mac", "--mac-source", &clean_mac, "-j", "DROP",
            ])
            .output();
    }

    fn unblock_device(
        mac: &str,
        ap_interface: &str,
        blocked_macs: &Arc<Mutex<Vec<BlockedMacEntry>>>,
    ) {
        let clean_mac = mac.trim().to_lowercase();
        {
            let mut list = blocked_macs.lock().unwrap();
            list.retain(|b| b.mac.to_lowercase() != clean_mac);
        }

        Self::sync_deny_file(blocked_macs);

        // Remove iptables rules
        let _ = Command::new("iptables")
            .args([
                "-D", "FORWARD", "-i", ap_interface, "-m", "mac", "--mac-source", &clean_mac, "-j", "DROP",
            ])
            .output();
        let _ = Command::new("iptables")
            .args([
                "-D", "INPUT", "-i", ap_interface, "-m", "mac", "--mac-source", &clean_mac, "-j", "DROP",
            ])
            .output();
    }

    fn resync_hostapd_channel(_ap_interface: &str, new_channel: u32, new_mode: &str) -> bool {
        let conf_path = "/tmp/rust_hostapd.conf";
        if let Ok(content) = std::fs::read_to_string(conf_path) {
            let mut new_lines = Vec::new();
            for line in content.lines() {
                if line.starts_with("channel=") {
                    new_lines.push(format!("channel={}", new_channel));
                } else if line.starts_with("hw_mode=") {
                    new_lines.push(format!("hw_mode={}", new_mode));
                } else {
                    new_lines.push(line.to_string());
                }
            }
            if new_mode == "a" && !content.contains("ieee80211n=") {
                new_lines.push("ieee80211n=1".to_string());
            }
            let _ = std::fs::write(conf_path, new_lines.join("\n") + "\n");

            let _ = Command::new("killall").arg("hostapd").output();
            std::thread::sleep(std::time::Duration::from_millis(500));

            let log_file = std::fs::File::create("/tmp/rust_hostapd.log").ok();
            let mut cmd = Command::new("hostapd");
            cmd.arg(conf_path);
            if let Some(f) = log_file {
                if let Ok(f_err) = f.try_clone() {
                    cmd.stdout(std::process::Stdio::from(f));
                    cmd.stderr(std::process::Stdio::from(f_err));
                }
            }
            return cmd.spawn().is_ok();
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let s = Settings {
            interface: "wlp2s0".into(),
            ssid: "My Hotspot = café \\ tab\there".into(),
            password: "p@ss=word\nline".into(),
            ap_interface: "ap1".into(),
            band_mode: BandMode::Force5GHz,
            custom_channel: "149".into(),
            auto_resolve_dfs: false,
            max_connections: 7,
            close_to_tray: false,
        };
        let blocked = vec![BlockedMacEntry {
            mac: "aa:bb:cc:dd:ee:ff".into(),
            hostname: "phone\tx".into(),
            blocked_at: "12:00:00 UTC".into(),
        }];
        let (s2, b2) = parse_settings(&serialize_settings(&s, &blocked));
        assert_eq!(s, s2);
        assert_eq!(blocked, b2);
    }

    #[test]
    fn empty_or_garbage_gives_defaults() {
        let (s, b) = parse_settings("garbage\nmax_connections=999\nband_mode=weird\n");
        assert_eq!(s.max_connections, 32);
        assert_eq!(s.band_mode, BandMode::Auto);
        assert_eq!(s.ssid, Settings::default().ssid);
        assert!(b.is_empty());
    }
}
