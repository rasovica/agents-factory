//! factory-tray: Windows system-tray companion for a running
//! agent-factory orchestrator.
//!
//! Polls `GET /api/status` every 2s and mirrors factory state on the tray
//! icon (colour-coded status dot) and tooltip. The context menu can:
//!   - open the kanban board in the default browser (double-click works too)
//!   - "Pause after current ticket" / "Resume work" (global scheduler pause)
//!   - "Stop work now" (global pause + cancel the running ticket)
//!   - show orchestrator CPU%/RAM/uptime (from /proc on Linux hosts)
//!
//! The orchestrator usually runs inside WSL2; Windows loopback forwards to
//! the WSL2 guest, so the default `http://127.0.0.1:4319` reaches it.
//! Override with FACTORY_TRAY_API (or FACTORY_API); if the orchestrator has
//! FACTORY_ACCESS_TOKEN set, pass the same env var here for API auth.
//! Windows-only: on other platforms this binary just explains itself.
//!
//! Built as a Windows GUI-subsystem app (no console window); diagnostic
//! logs go to `%TEMP%\factory-tray.log`. The main thread pumps Win32
//! messages every loop iteration — tray-icon/muda dispatch right-click
//! menus and item clicks from their window procedure, which only runs
//! while the owning thread pumps (without this, menus never appear).

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::time::{Duration, Instant};

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "factory-tray is a Windows tray application. \
         On this platform, use the web board instead."
    );
}

#[cfg(windows)]
fn main() {
    if let Err(e) = run() {
        tlog(format!("fatal: {e}"));
        std::process::exit(1);
    }
}

/// Diagnostic log: stderr (invisible in the GUI subsystem) plus an
/// append-only file at `%TEMP%\factory-tray.log`.
#[cfg(windows)]
fn tlog(msg: String) {
    use std::io::Write;
    eprintln!("[factory-tray] {msg}");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::env::temp_dir().join("factory-tray.log"))
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// Pump queued Win32 messages on this thread. The tray icon's hidden
/// window belongs to the thread that created it (main), and tray-icon
/// shows the context menu / fires click events from its window
/// procedure — those only run while we dispatch here.
#[cfg(windows)]
fn pump_messages() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(windows)]
fn api_base() -> String {
    std::env::var("FACTORY_TRAY_API")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("FACTORY_API").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "http://127.0.0.1:4319".to_string())
        .trim_end_matches('/')
        .to_string()
}

#[cfg(windows)]
fn access_token() -> Option<String> {
    std::env::var("FACTORY_ACCESS_TOKEN").ok().filter(|v| !v.trim().is_empty())
}

/// Parsed subset of GET /api/status.
#[cfg(windows)]
#[derive(Clone, Debug, Default)]
struct Status {
    running: bool,
    busy_stage: Option<String>,
    global_paused: bool,
    needs_you: u64,
    ready: u64,
    blocked: u64,
    done: u64,
    uptime_secs: u64,
    cpu_percent: Option<f64>,
    rss_mb: Option<u64>,
    tokens_total: u64,
}

#[cfg(windows)]
fn parse_status(v: &serde_json::Value) -> Status {
    let get_u64 = |p: &[&str]| -> u64 {
        let mut cur = v;
        for k in p {
            match cur.get(k) {
                Some(x) => cur = x,
                None => return 0,
            }
        }
        cur.as_u64().unwrap_or(0)
    };
    Status {
        running: v.get("running").and_then(|x| x.as_bool()).unwrap_or(false),
        busy_stage: v.get("busy_stage").and_then(|x| x.as_str()).map(|s| s.to_string()),
        global_paused: v.get("global_paused").and_then(|x| x.as_bool()).unwrap_or(false),
        needs_you: get_u64(&["counts", "needs_you"]),
        ready: get_u64(&["counts", "ready"]),
        blocked: get_u64(&["counts", "blocked"]),
        done: get_u64(&["counts", "done"]),
        uptime_secs: v.get("uptime_secs").and_then(|x| x.as_u64()).unwrap_or(0),
        cpu_percent: v.get("cpu_percent").and_then(|x| x.as_f64()),
        rss_mb: v.get("rss_mb").and_then(|x| x.as_u64()),
        tokens_total: v.get("tokens_total").and_then(|x| x.as_u64()).unwrap_or(0),
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DisplayState {
    Disconnected,
    Idle,
    Running,
    Paused,
    NeedsYou,
    Blocked,
}

#[cfg(windows)]
impl DisplayState {
    fn dot_color(self) -> [u8; 4] {
        match self {
            DisplayState::Disconnected => [130, 130, 130, 255],
            DisplayState::Idle => [96, 140, 190, 255],
            DisplayState::Running => [70, 200, 110, 255],
            DisplayState::Paused => [245, 180, 60, 255],
            DisplayState::NeedsYou => [245, 120, 40, 255],
            DisplayState::Blocked => [230, 70, 60, 255],
        }
    }
    fn label(self) -> &'static str {
        match self {
            DisplayState::Disconnected => "not reachable",
            DisplayState::Idle => "idle",
            DisplayState::Running => "running",
            DisplayState::Paused => "paused",
            DisplayState::NeedsYou => "needs you",
            DisplayState::Blocked => "blocked",
        }
    }
}

#[cfg(windows)]
fn display_state(s: Option<&Status>) -> DisplayState {
    match s {
        None => DisplayState::Disconnected,
        Some(s) if s.blocked > 0 => DisplayState::Blocked,
        Some(s) if s.global_paused => DisplayState::Paused,
        Some(s) if s.running => DisplayState::Running,
        Some(s) if s.needs_you > 0 => DisplayState::NeedsYou,
        Some(_) => DisplayState::Idle,
    }
}

/// Draw a 32×32 tray icon procedurally: slate rounded square, a little
/// factory glyph (chimney + sawtooth roof), and a status dot bottom-right.
#[cfg(windows)]
fn make_icon(dot: [u8; 4]) -> tray_icon::Icon {
    let (w, h) = (32i32, 32i32);
    let mut px = vec![0u8; (w * h * 4) as usize];
    let mut set = |x: i32, y: i32, c: [u8; 4]| {
        if x >= 0 && y >= 0 && x < w && y < h {
            let i = ((y * w + x) * 4) as usize;
            px[i..i + 4].copy_from_slice(&c);
        }
    };
    let bg = [38, 44, 56, 255];
    let fg = [225, 230, 240, 255];
    // Rounded-rect background (corner radius ~4).
    for y in 3..29 {
        for x in 3..29 {
            let dx = if x < 7 { 7 - x } else if x > 24 { x - 24 } else { 0 };
            let dy = if y < 7 { 7 - y } else if y > 24 { y - 24 } else { 0 };
            if (x < 7 || x > 24) && (y < 7 || y > 24) && dx * dx + dy * dy > 16 {
                continue;
            }
            set(x, y, bg);
        }
    }
    // Chimney.
    for y in 9..17 {
        for x in 8..12 {
            set(x, y, fg);
        }
    }
    // Sawtooth roof over the body.
    for x in 8i32..25 {
        let d1 = (x - 11).abs();
        let d2 = (x - 20).abs();
        let hh = (4 - d1.min(d2)).max(0);
        for y in (17 - hh)..17 {
            set(x, y, fg);
        }
    }
    // Body.
    for y in 17..25 {
        for x in 8..25 {
            set(x, y, fg);
        }
    }
    // Window cut-outs.
    for wx in [12, 16, 20] {
        set(wx, 20, bg);
        set(wx + 1, 20, bg);
        set(wx, 21, bg);
        set(wx + 1, 21, bg);
    }
    // Status dot with a light ring (bottom-right).
    for dy in -5..=5 {
        for dx in -5..=5 {
            let d2 = dx * dx + dy * dy;
            if d2 <= 16 {
                set(24 + dx, 24 + dy, dot);
            } else if d2 <= 25 {
                set(24 + dx, 24 + dy, [240, 240, 240, 255]);
            }
        }
    }
    tray_icon::Icon::from_rgba(px, w as u32, h as u32).expect("valid icon pixels")
}

#[cfg(windows)]
fn fmt_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}d {}h", secs / 86_400, (secs % 86_400) / 3600)
    }
}

#[cfg(windows)]
fn status_line(s: Option<&Status>) -> String {
    match s {
        None => "Factory: not reachable".to_string(),
        Some(s) => {
            let mut parts = vec![format!("Factory: {}", display_state(Some(s)).label())];
            if s.running {
                if let Some(stage) = &s.busy_stage {
                    parts.push(format!("({stage})"));
                }
            }
            if s.needs_you > 0 {
                parts.push(format!("· {} need you", s.needs_you));
            }
            if s.blocked > 0 {
                parts.push(format!("· {} blocked", s.blocked));
            }
            if s.ready > 0 {
                parts.push(format!("· {} ready", s.ready));
            }
            if s.done > 0 {
                parts.push(format!("· {} done", s.done));
            }
            parts.join(" ")
        }
    }
}

#[cfg(windows)]
fn metrics_line(s: Option<&Status>) -> String {
    match s {
        None => "CPU — · RAM —".to_string(),
        Some(s) => {
            let cpu = s.cpu_percent.map(|c| format!("{c:.0}%")).unwrap_or_else(|| "—".to_string());
            let ram = s.rss_mb.map(|m| format!("{m} MB")).unwrap_or_else(|| "—".to_string());
            format!(
                "CPU {cpu} · RAM {ram} · up {} · {}k tokens",
                fmt_uptime(s.uptime_secs),
                s.tokens_total / 1000
            )
        }
    }
}

#[cfg(windows)]
fn fetch_status(api: &str) -> Option<Status> {
    let mut req = ureq::get(&format!("{api}/api/status")).timeout(Duration::from_secs(3));
    if let Some(t) = access_token() {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    let resp = req.call().ok()?;
    let v: serde_json::Value = resp.into_json().ok()?;
    Some(parse_status(&v))
}

#[cfg(windows)]
fn post_control(api: &str, path: &str, body: serde_json::Value) {
    let mut req = ureq::post(&format!("{api}{path}"))
        .timeout(Duration::from_secs(5))
        .set("Content-Type", "application/json");
    if let Some(t) = access_token() {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    match req.send_string(&body.to_string()) {
        Ok(_) => tlog(format!("POST {path} ok")),
        Err(e) => tlog(format!("POST {path} failed: {e}")),
    }
}

#[cfg(windows)]
fn open_board(api: &str) {
    // url.dll FileProtocolHandler: opens the URL in the default browser.
    match std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", api])
        .spawn()
    {
        Ok(_) => tlog(format!("opened {api}")),
        Err(e) => tlog(format!("failed to open browser: {e}")),
    }
}

#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{TrayIconBuilder, TrayIconEvent};

    let api = api_base();
    tlog(format!("polling {api}/api/status"));

    let status_item = MenuItem::new("Factory: …", false, None);
    let metrics_item = MenuItem::new("CPU — · RAM —", false, None);
    let open_item = MenuItem::with_id(MenuId::new("open"), "Open factory board", true, None);
    let pause_item = MenuItem::with_id(MenuId::new("pause"), "Pause after current ticket", false, None);
    let resume_item = MenuItem::with_id(MenuId::new("resume"), "Resume work", false, None);
    let stop_item = MenuItem::with_id(MenuId::new("stop"), "Stop work now", false, None);
    let quit_item = MenuItem::with_id(MenuId::new("quit"), "Quit tray", true, None);

    let menu = Menu::new();
    menu.append(&status_item)?;
    menu.append(&metrics_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&open_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&pause_item)?;
    menu.append(&resume_item)?;
    menu.append(&stop_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit_item)?;

    let initial = DisplayState::Disconnected;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("agent-factory tray")
        .with_icon(make_icon(initial.dot_color()))
        .build()?;
    // Show the context menu on right-click (also the default; be explicit).
    tray.set_show_menu_on_right_click(true);

    let menu_receiver = MenuEvent::receiver();
    let tray_receiver = TrayIconEvent::receiver();

    let mut last_state: Option<DisplayState> = None;
    let mut last_status_text = String::new();
    let mut last_metrics_text = String::new();
    let mut last_tooltip = String::new();
    let mut status: Option<Status>; // assigned by the immediate first poll below
    let mut next_poll = Instant::now(); // poll immediately

    loop {
        // Dispatch tray window messages (right-click menu, clicks, timers);
        // without pumping, tray-icon's window procedure never runs.
        pump_messages();

        // Menu actions.
        match menu_receiver.try_recv() {
            Ok(event) => match event.id.as_ref() {
                "open" => open_board(&api),
                "pause" => {
                    post_control(&api, "/api/control/global-pause", serde_json::json!({"paused": true}));
                    next_poll = Instant::now();
                }
                "resume" => {
                    post_control(&api, "/api/control/global-pause", serde_json::json!({"paused": false}));
                    next_poll = Instant::now();
                }
                "stop" => {
                    post_control(&api, "/api/control/stop-now", serde_json::json!({}));
                    next_poll = Instant::now();
                }
                "quit" => {
                    tlog("quitting".to_string());
                    std::process::exit(0);
                }
                _ => {}
            },
            Err(e) if e.is_empty() => {}
            Err(e) if e.is_disconnected() => {
                tlog("menu event channel closed".to_string());
                break;
            }
            Err(_) => {}
        }

        // Double-click icon → open board.
        if let Ok(ev) = tray_receiver.try_recv() {
            if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
                open_board(&api);
            }
        }

        // Poll the factory every 2s and refresh the tray.
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + Duration::from_secs(2);
            status = fetch_status(&api);
            let state = display_state(status.as_ref());
            if last_state != Some(state) {
                tlog(format!("state {} -> {}", last_state.map(|s| s.label()).unwrap_or("start"), state.label()));
                let _ = tray.set_icon(Some(make_icon(state.dot_color())));
                last_state = Some(state);
            }
            let st = status_line(status.as_ref());
            if st != last_status_text {
                status_item.set_text(&st);
                last_status_text = st;
            }
            let mt = metrics_line(status.as_ref());
            if mt != last_metrics_text {
                metrics_item.set_text(&mt);
                last_metrics_text = mt;
            }
            let connected = status.is_some();
            pause_item.set_enabled(connected && !status.as_ref().map(|s| s.global_paused).unwrap_or(true));
            resume_item.set_enabled(connected && status.as_ref().map(|s| s.global_paused).unwrap_or(false));
            stop_item.set_enabled(connected && status.as_ref().map(|s| s.running).unwrap_or(false));
            let mut tooltip = format!("agent-factory — {}", status_line(status.as_ref()));
            tooltip.truncate(120);
            if tooltip != last_tooltip {
                let _ = tray.set_tooltip(Some(&tooltip));
                last_tooltip = tooltip;
            }
        }

        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}
