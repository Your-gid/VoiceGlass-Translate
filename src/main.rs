#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod audio;
mod config;
mod live;
mod policy;

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
#[cfg(target_os = "windows")]
use tao::platform::windows::WindowExtWindows;
use tao::window::{ResizeDirection, WindowBuilder};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::HWND;
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, GWL_EXSTYLE, LWA_ALPHA, WS_EX_LAYERED,
};
use wry::WebViewBuilder;

use audio::{install_vbcable_async, list_audio_devices, play_test_tone, start_capture, start_playback, CaptureHandle};
use config::{load_config, load_history, save_config, save_history, AppConfig, CallRecord};
use live::EngineController;
use std::sync::atomic::{AtomicBool, AtomicU64};
use tokio::sync::mpsc;

enum UserEvent {
    EvalJs(String),
    IpcMsg(String),
    BringToFront,
    TogglePinTop,
}

#[cfg(target_os = "windows")]
fn spawn_global_hotkey_listener(proxy: EventLoopProxy<UserEvent>) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};
    std::thread::spawn(move || unsafe {
        const HOTKEY_TOP: i32 = 2;
        if RegisterHotKey(std::ptr::null_mut(), HOTKEY_TOP, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, 0x20) == 0 {
            eprintln!("[Hotkey] Failed to register Ctrl+Shift+Space");
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY && msg.wParam == HOTKEY_TOP as usize {
                let _ = proxy.send_event(UserEvent::TogglePinTop);
            }
        }
    });
}

#[cfg(not(target_os = "windows"))]
fn spawn_global_hotkey_listener(_proxy: EventLoopProxy<UserEvent>) {}

#[cfg(target_os = "windows")]
fn apply_opacity(window: &tao::window::Window, opacity: f64) {
    unsafe {
        let h = window.hwnd() as HWND;
        let ex = GetWindowLongW(h, GWL_EXSTYLE);
        SetWindowLongW(h, GWL_EXSTYLE, ex | WS_EX_LAYERED as i32);
        let alpha = (opacity.clamp(0.35, 1.0) * 255.0).round() as u8;
        SetLayeredWindowAttributes(h, 0, alpha, LWA_ALPHA);
    }
}

#[cfg(not(target_os = "windows"))]
fn apply_opacity(_window: &tao::window::Window, _opacity: f64) {}

/// Generate a crisp 64x64 RGBA icon depicting audio level sliders (🎚) for runtime window, taskbar & tray.
fn build_slider_rgba() -> Vec<u8> {
    const S: usize = 64;
    let mut rgba = vec![0u8; S * S * 4];
    let set_px = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
        if x < 0 || y < 0 || x >= S as i32 || y >= S as i32 {
            return;
        }
        let idx = ((y as usize) * S + (x as usize)) * 4;
        let af = a as f32 / 255.0;
        let inv = 1.0 - af;
        buf[idx] = (r as f32 * af + buf[idx] as f32 * inv) as u8;
        buf[idx + 1] = (g as f32 * af + buf[idx + 1] as f32 * inv) as u8;
        buf[idx + 2] = (b as f32 * af + buf[idx + 2] as f32 * inv) as u8;
        buf[idx + 3] = (buf[idx + 3] as f32 + a as f32 * (1.0 - buf[idx + 3] as f32 / 255.0)).min(255.0) as u8;
    };

    // Dark rounded-square badge (#121218)
    for y in 0..S as i32 {
        for x in 0..S as i32 {
            let dx = (x as f32 - 31.5).abs() - 22.0;
            let dy = (y as f32 - 31.5).abs() - 22.0;
            let d = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - 8.0;
            if d < 0.5 {
                let cov = ((0.5 - d).clamp(0.0, 1.0) * 255.0) as u8;
                set_px(&mut rgba, x, y, 18, 18, 24, cov);
            }
        }
    }

    // Three vertical audio fader tracks + knobs (🎚)
    let tracks: [(i32, i32); 3] = [(18, 22), (32, 38), (46, 26)];
    for &(tx, ky) in &tracks {
        for y in 14..50 {
            for x in (tx - 2)..=(tx + 2) {
                let col = if y >= ky { (235, 240, 248) } else { (110, 118, 130) };
                set_px(&mut rgba, x, y, col.0, col.1, col.2, 240);
            }
        }
        // Horizontal fader knob
        for y in (ky - 4)..=(ky + 4) {
            for x in (tx - 6)..=(tx + 6) {
                let dx = (x - tx).abs() as f32 - 4.0;
                let dy = (y - ky).abs() as f32 - 2.0;
                let d = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - 2.0;
                if d < 0.6 {
                    let cov = ((0.6 - d).clamp(0.0, 1.0) * 255.0) as u8;
                    set_px(&mut rgba, x, y, 250, 250, 252, cov);
                }
            }
        }
    }
    rgba
}

fn build_speaking_head_icon() -> Option<tao::window::Icon> {
    tao::window::Icon::from_rgba(build_slider_rgba(), 64, 64).ok()
}

#[cfg(target_os = "windows")]
static TRAY_PROXY: std::sync::OnceLock<EventLoopProxy<UserEvent>> = std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP};
    const WM_TRAY: u32 = 0x0400 + 42;
    if msg == WM_TRAY {
        let ev = (lparam as u32) & 0xFFFF;
        if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK || ev == WM_RBUTTONUP {
            if let Some(p) = TRAY_PROXY.get() {
                let _ = p.send_event(UserEvent::BringToFront);
            }
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(target_os = "windows")]
fn spawn_tray_icon(proxy: EventLoopProxy<UserEvent>) {
    let _ = TRAY_PROXY.set(proxy);
    std::thread::spawn(move || unsafe {
        use windows_sys::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows_sys::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NOTIFYICONDATAW};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateIconIndirect, CreateWindowExW, DestroyIcon, GetMessageW, RegisterClassW,
            ICONINFO, MSG, WNDCLASSW,
        };

        const WM_TRAY: u32 = 0x0400 + 42;
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls_name: Vec<u16> = "VoiceGlassTrayWnd\0".encode_utf16().collect();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinst,
            lpszClassName: cls_name.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            cls_name.as_ptr(),
            cls_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );

        // Convert RGBA slider icon to BGRA HICON for the Windows notification area
        let mut bgra = build_slider_rgba();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let hbm_color = CreateBitmap(64, 64, 1, 32, bgra.as_ptr() as *const _);
        let mask_bytes = vec![0u8; 64 * 64 / 8];
        let hbm_mask = CreateBitmap(64, 64, 1, 1, mask_bytes.as_ptr() as *const _);
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii);
        DeleteObject(hbm_color as _);
        DeleteObject(hbm_mask as _);

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = hicon;
        let tip: Vec<u16> = "VoiceGlass\0".encode_utf16().collect();
        for (i, &c) in tip.iter().enumerate().take(nid.szTip.len()) {
            nid.szTip[i] = c;
        }
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
        let _ = DestroyIcon(hicon);
    });
}

#[cfg(not(target_os = "windows"))]
fn spawn_tray_icon(_proxy: EventLoopProxy<UserEvent>) {}

fn languages_json() -> Value {
    json!([
        {"code": "ru", "name": "Русский"},
        {"code": "en", "name": "English"},
        {"code": "es", "name": "Español"},
        {"code": "de", "name": "Deutsch"},
        {"code": "fr", "name": "Français"},
        {"code": "it", "name": "Italiano"},
        {"code": "pt", "name": "Português"},
        {"code": "zh", "name": "中文 (Chinese)"},
        {"code": "ja", "name": "日本語 (Japanese)"},
        {"code": "ko", "name": "한국어 (Korean)"},
        {"code": "uk", "name": "Українська"},
        {"code": "tr", "name": "Türkçe"},
        {"code": "pl", "name": "Polski"},
        {"code": "ar", "name": "العربية"},
        {"code": "hi", "name": "हिन्दी"}
    ])
}

fn voices_json() -> Value {
    json!([
        {"id": "Aoede", "name": "Aoede (clear female)"},
        {"id": "Kore", "name": "Kore (crisp female)"},
        {"id": "Leda", "name": "Leda (soft female)"},
        {"id": "Puck", "name": "Puck (lively male)"},
        {"id": "Charon", "name": "Charon (deep male)"},
        {"id": "Fenrir", "name": "Fenrir (confident male)"},
        {"id": "Orus", "name": "Orus (calm male)"},
        {"id": "", "name": "Auto (speaker voice clone)"}
    ])
}

fn main() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy: EventLoopProxy<UserEvent> = event_loop.create_proxy();

    let cfg_arc = Arc::new(Mutex::new(load_config()));
    let initial_cfg = cfg_arc.lock().unwrap().clone();
    policy::restore_if_stuck_on_virtual(initial_cfg.mic.input_device.as_deref(), initial_cfg.sys.output_device.as_deref());

    let app_icon = build_speaking_head_icon();
    let window = WindowBuilder::new()
        .with_title("VoiceGlass")
        .with_window_icon(app_icon.clone())
        .with_inner_size(LogicalSize::new(920.0, 580.0))
        .with_min_inner_size(LogicalSize::new(280.0, 300.0))
        .with_decorations(false)
        .with_transparent(false)
        .with_resizable(true)
        .with_always_on_top(initial_cfg.always_on_top)
        .build(&event_loop)
        .expect("Failed to create window");

    apply_opacity(&window, initial_cfg.opacity);
    spawn_global_hotkey_listener(proxy.clone());
    spawn_tray_icon(proxy.clone());

    let proxy_emit = proxy.clone();
    let emit = Arc::new(move |ev: &str, payload: Value| {
        let js = format!(
            "window.onVoiceGlassEvent && window.onVoiceGlassEvent({}, {});",
            serde_json::to_string(ev).unwrap_or_default(),
            serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into())
        );
        let _ = proxy_emit.send_event(UserEvent::EvalJs(js));
    });

    let engine = Arc::new(EngineController::new(emit.clone()));
    let proxy_ipc = proxy.clone();
    let saved_defaults: Arc<Mutex<Option<policy::SavedDefaults>>> = Arc::new(Mutex::new(None));
    {
        let inv_boot = list_audio_devices();
        if inv_boot.has_virtual_cable && inv_boot.has_second_cable {
            *saved_defaults.lock().unwrap() = Some(policy::switch_to_virtual_defaults());
        }
    }
    let archive_state: Arc<Mutex<Option<(tao::window::Window, wry::WebView)>>> = Arc::new(Mutex::new(None));
    let selected_call: Arc<Mutex<Option<CallRecord>>> = Arc::new(Mutex::new(None));

    // Live setup-screen audio level preview (runs only when engine is idle)
    let preview_mic_lvl = Arc::new(Mutex::new(0.0f32));
    let preview_sys_lvl = Arc::new(Mutex::new(0.0f32));
    let preview_caps: Arc<Mutex<(Option<CaptureHandle>, Option<CaptureHandle>)>> =
        Arc::new(Mutex::new((None, None)));

    let start_preview = {
        let pm = preview_mic_lvl.clone();
        let ps = preview_sys_lvl.clone();
        let pc = preview_caps.clone();
        let is_virtual = |n: &str| {
            let low = n.to_lowercase();
            low.contains("cable") || low.contains("hi-fi")
        };
        move |cfg: &AppConfig| {
            let mut guard = pc.lock().unwrap();
            guard.0 = None;
            guard.1 = None;
            let inv = list_audio_devices();
            let mic_dev = cfg.mic.input_device.clone().or_else(|| {
                inv.default_mic.as_ref().filter(|n| !is_virtual(n)).cloned()
                    .or_else(|| inv.mics.iter().find(|d| !is_virtual(&d.name)).map(|d| d.name.clone()))
                    .or_else(|| inv.default_mic.clone())
            });
            let sys_dev = cfg.sys.input_device.clone().or(inv.default_loopback.clone());
            let (mic_pb, sys_pb) = if inv.has_virtual_cable && inv.has_second_cable {
                let m_out = cfg.mic.output_device.clone().or(inv.default_mic_out.clone());
                let s_out = cfg.sys.output_device.clone().or_else(|| {
                    inv.default_out.as_ref().filter(|n| !is_virtual(n)).cloned()
                        .or_else(|| inv.outputs.iter().find(|d| !is_virtual(&d.name)).map(|d| d.name.clone()))
                        .or_else(|| inv.default_out.clone())
                });
                (
                    start_playback(m_out.as_deref()).ok().map(|pb| (Arc::new(pb), Arc::new(AtomicBool::new(false)))),
                    start_playback(s_out.as_deref()).ok().map(|pb| (Arc::new(pb), Arc::new(AtomicBool::new(false)))),
                )
            } else {
                (None, None)
            };
            let (tx1, _rx1) = mpsc::channel(4);
            let (tx2, _rx2) = mpsc::channel(4);
            if let Ok(h1) = start_capture(mic_dev.as_deref(), false, Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)), pm.clone(), tx1, mic_pb) {
                guard.0 = Some(h1);
            }
            if let Ok(h2) = start_capture(sys_dev.as_deref(), true, Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)), ps.clone(), tx2, sys_pb) {
                guard.1 = Some(h2);
            }
        }
    };
    start_preview(&initial_cfg);

    let main_html = include_str!("../ui/index.html").replace("/*__I18N_JS__*/", include_str!("../ui/i18n.js"));
    let webview = WebViewBuilder::new()
        .with_transparent(false)
        .with_background_color((13, 13, 17, 255))
        .with_html(main_html)
        .with_ipc_handler(move |req| {
            let _ = proxy_ipc.send_event(UserEvent::IpcMsg(req.body().to_string()));
        })
        .build(&window)
        .expect("Failed to create WebView2");

    // Background level meter loop (streams live levels both in idle preview and active meeting)
    let eng_meter = engine.clone();
    let emit_meter = emit.clone();
    let pm_loop = preview_mic_lvl.clone();
    let ps_loop = preview_sys_lvl.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(120));
        if eng_meter.is_running() {
            emit_meter("status", eng_meter.status_json());
        } else {
            let ml = *pm_loop.lock().unwrap();
            let sl = *ps_loop.lock().unwrap();
            emit_meter("preview_levels", json!({ "mic": ml, "sys": sl }));
        }
    });

    event_loop.run(move |event, el_target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::EvalJs(js)) => {
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UserEvent::TogglePinTop) => {
                let (next_pin, op) = {
                    let mut c = cfg_arc.lock().unwrap();
                    c.always_on_top = !c.always_on_top;
                    (c.always_on_top, c.opacity)
                };
                window.set_minimized(false);
                window.set_visible(true);
                window.set_always_on_top(next_pin);
                #[cfg(target_os = "windows")]
                {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        SetForegroundWindow, SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST,
                        SWP_NOMOVE, SWP_NOSIZE,
                    };
                    let h = window.hwnd() as HWND;
                    unsafe {
                        let z = if next_pin { HWND_TOPMOST } else { HWND_NOTOPMOST };
                        let _ = SetWindowPos(h, z, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                        if next_pin {
                            let _ = SetForegroundWindow(h);
                        }
                    }
                }
                apply_opacity(&window, op);
            }
            Event::UserEvent(UserEvent::BringToFront) => {
                window.set_minimized(false);
                window.set_visible(true);
                window.set_focus();
                let (pin, op) = {
                    let c = cfg_arc.lock().unwrap();
                    (c.always_on_top, c.opacity)
                };
                #[cfg(target_os = "windows")]
                {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{
                        SetForegroundWindow, SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST,
                        SWP_NOMOVE, SWP_NOSIZE,
                    };
                    let h = window.hwnd() as HWND;
                    unsafe {
                        let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                        if !pin {
                            let _ = SetWindowPos(h, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
                        }
                        let _ = SetForegroundWindow(h);
                    }
                }
                apply_opacity(&window, op);
            }
            Event::UserEvent(UserEvent::IpcMsg(raw)) => {
                if let Ok(msg) = serde_json::from_str::<Value>(&raw) {
                    let cmd = msg.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
                    let req_id = msg.get("id").and_then(|v| v.as_u64());
                    let args = msg.get("args").cloned().unwrap_or(json!({}));
                    let mut reply: Option<Value> = None;

                    match cmd {
                        "init" => {
                            let c = cfg_arc.lock().unwrap().clone();
                            let devs = list_audio_devices();
                            let hist = load_history();
                            reply = Some(json!({
                                "config": c,
                                "devices": devs,
                                "history": hist,
                                "languages": languages_json(),
                                "voices": voices_json(),
                                "os": std::env::consts::OS
                            }));
                        }
                        "refresh_devices" => {
                            reply = Some(json!({ "devices": list_audio_devices(), "os": std::env::consts::OS }));
                        }
                        "delete_history" => {
                            let del_id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            let mut hist = load_history();
                            hist.retain(|h| h.id != del_id);
                            save_history(&hist);
                            reply = Some(json!({ "history": hist }));
                        }
                        "open_archive" => {
                            let call_id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
                            if let Some(rec) = load_history().into_iter().find(|h| h.id == call_id) {
                                *selected_call.lock().unwrap() = Some(rec.clone());
                                let mut guard = archive_state.lock().unwrap();
                                if let Some((_, ref awv)) = *guard {
                                    let js = format!("window.loadArchiveCall && window.loadArchiveCall({});", serde_json::to_string(&rec).unwrap_or_default());
                                    let _ = awv.evaluate_script(&js);
                                } else {
                                    let aw = WindowBuilder::new()
                                        .with_title("VoiceGlass · Archive")
                                        .with_window_icon(app_icon.clone())
                                        .with_inner_size(LogicalSize::new(390.0, 520.0))
                                        .with_min_inner_size(LogicalSize::new(280.0, 300.0))
                                        .with_decorations(false)
                                        .with_transparent(false)
                                        .with_resizable(true)
                                        .build(el_target)
                                        .expect("Archive window");
                                    apply_opacity(&aw, cfg_arc.lock().unwrap().opacity);
                                    let p_arch = proxy.clone();
                                    let arch_html = include_str!("../ui/archive.html").replace("/*__I18N_JS__*/", include_str!("../ui/i18n.js"));
                                    let awv = WebViewBuilder::new()
                                        .with_transparent(false)
                                        .with_background_color((13, 13, 17, 255))
                                        .with_html(arch_html)
                                        .with_ipc_handler(move |req| {
                                            let _ = p_arch.send_event(UserEvent::IpcMsg(req.body().to_string()));
                                        })
                                        .build(&aw)
                                        .expect("Archive webview");
                                    *guard = Some((aw, awv));
                                }
                            }
                            reply = Some(json!({ "ok": true }));
                        }
                        "archive_ready" => {
                            if let Some(ref rec) = *selected_call.lock().unwrap() {
                                if let Some((_, ref awv)) = *archive_state.lock().unwrap() {
                                    let lang = cfg_arc.lock().unwrap().ui_lang.clone();
                                    let js = format!(
                                        "window.setArchiveLang && window.setArchiveLang({}); window.loadArchiveCall && window.loadArchiveCall({});",
                                        serde_json::to_string(&lang).unwrap_or_default(),
                                        serde_json::to_string(rec).unwrap_or_default()
                                    );
                                    let _ = awv.evaluate_script(&js);
                                }
                            }
                        }
                        "archive_drag" => {
                            if let Some((ref aw, _)) = *archive_state.lock().unwrap() {
                                let _ = aw.drag_window();
                            }
                        }
                        "archive_resize" => {
                            let edge = args.get("edge").and_then(|v| v.as_str()).unwrap_or("");
                            let dir = match edge {
                                "left" => Some(ResizeDirection::West),
                                "right" => Some(ResizeDirection::East),
                                "top" => Some(ResizeDirection::North),
                                "bottom" => Some(ResizeDirection::South),
                                "bottom-right" => Some(ResizeDirection::SouthEast),
                                _ => None,
                            };
                            if let (Some(d), Some((ref aw, _))) = (dir, &*archive_state.lock().unwrap()) {
                                let _ = aw.drag_resize_window(d);
                            }
                        }
                        "archive_close" => {
                            *archive_state.lock().unwrap() = None;
                        }
                        "archive_continue" => {
                            if let Some(ref rec) = *selected_call.lock().unwrap() {
                                let rec_c = rec.clone();
                                engine.set_seed_call(Some(rec_c.clone()));
                                *archive_state.lock().unwrap() = None;
                                let _ = proxy.send_event(UserEvent::BringToFront);
                                emit("continue_call", json!({ "messages": rec_c.messages }));
                            }
                        }
                        "save_settings" => {
                            if let Ok(new_cfg) = serde_json::from_value::<AppConfig>(args) {
                                *cfg_arc.lock().unwrap() = new_cfg.clone();
                                save_config(&new_cfg);
                                if !engine.is_running() {
                                    start_preview(&new_cfg);
                                }
                                reply = Some(serde_json::to_value(new_cfg).unwrap_or(json!({})));
                            }
                        }
                        "test_output" => {
                            let dev = args.get("device").and_then(|v| v.as_str());
                            match play_test_tone(dev) {
                                Ok(_) => reply = Some(json!({ "ok": true })),
                                Err(e) => {
                                    emit("error", json!({ "message": format!("Output test: {e}") }));
                                    reply = Some(json!({ "ok": false }));
                                }
                            }
                        }
                        "start_engine" => {
                            {
                                let mut g = preview_caps.lock().unwrap();
                                g.0 = None;
                                g.1 = None;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(80));
                            let mut c = cfg_arc.lock().unwrap().clone();
                            let inv = list_audio_devices();
                            let is_virtual = |n: &str| {
                                let low = n.to_lowercase();
                                low.contains("cable") || low.contains("hi-fi")
                            };
                            if c.mic.input_device.is_none() {
                                c.mic.input_device = inv.default_mic.as_ref().filter(|n| !is_virtual(n)).cloned()
                                    .or_else(|| inv.mics.iter().find(|d| !is_virtual(&d.name)).map(|d| d.name.clone()))
                                    .or_else(|| inv.default_mic.clone());
                            }
                            if c.mic.output_device.is_none() {
                                c.mic.output_device = inv.default_mic_out.clone();
                            }
                            if c.sys.input_device.is_none() {
                                c.sys.input_device = inv.default_loopback.clone();
                            }
                            if c.sys.output_device.is_none() {
                                c.sys.output_device = inv.default_out.as_ref().filter(|n| !is_virtual(n)).cloned()
                                    .or_else(|| inv.outputs.iter().find(|d| !is_virtual(&d.name)).map(|d| d.name.clone()))
                                    .or_else(|| inv.default_out.clone());
                            }
                            if inv.has_virtual_cable && inv.has_second_cable && saved_defaults.lock().unwrap().is_none() {
                                *saved_defaults.lock().unwrap() = Some(policy::switch_to_virtual_defaults());
                            }
                            match engine.start(c) {
                                Ok(_) => reply = Some(json!({ "ok": true })),
                                Err(e) => {
                                    emit("error", json!({ "message": e }));
                                    reply = Some(json!({ "ok": false }));
                                }
                            }
                        }
                        "stop_engine" => {
                            engine.stop();
                            let c = cfg_arc.lock().unwrap().clone();
                            start_preview(&c);
                            reply = Some(json!({ "ok": true }));
                        }
                        "set_muted" => {
                            let ch = args.get("channel").and_then(|v| v.as_str()).unwrap_or("mic");
                            let muted = args.get("muted").and_then(|v| v.as_bool()).unwrap_or(false);
                            engine.set_muted(ch, muted);
                            reply = Some(json!({ "ok": true }));
                        }
                        "set_translate_voice" => {
                            let ch = args.get("channel").and_then(|v| v.as_str()).unwrap_or("mic");
                            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                            engine.set_translate_voice(ch, enabled);
                            reply = Some(json!({ "ok": true }));
                        }
                        "install_vbcable" => {
                            let emit_vb = emit.clone();
                            let _ = install_vbcable_async(move || {
                                emit_vb("devices_updated", json!({ "devices": list_audio_devices() }));
                            });
                            reply = Some(json!({ "ok": true }));
                        }
                        "set_opacity" => {
                            let val = args.get("opacity").and_then(|v| v.as_f64()).unwrap_or(0.88);
                            apply_opacity(&window, val);
                            reply = Some(json!({ "ok": true }));
                        }
                        "set_always_on_top" => {
                            let flag = args.get("flag").and_then(|v| v.as_bool()).unwrap_or(false);
                            let op = cfg_arc.lock().unwrap().opacity;
                            window.set_always_on_top(flag);
                            apply_opacity(&window, op);
                            reply = Some(json!({ "ok": true }));
                        }
                        "set_window_mode" => {
                            let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("normal");
                            if window.is_maximized() {
                                window.set_maximized(false);
                            }
                            let pin = cfg_arc.lock().unwrap().always_on_top;
                            let mon = window.current_monitor().or_else(|| window.primary_monitor());
                            let (mx, my, mw, mh) = if let Some(m) = mon {
                                let sf = m.scale_factor();
                                let pos = m.position().to_logical::<f64>(sf);
                                let sz = m.size().to_logical::<f64>(sf);
                                (pos.x, pos.y, sz.width, sz.height)
                            } else {
                                (0.0, 0.0, 1920.0, 1080.0)
                            };
                            if mode == "meeting" {
                                let w = (mw * 0.56).clamp(680.0, 1040.0);
                                let h = (mh * 0.36).clamp(300.0, 420.0);
                                // Place 2/3 of the window to the right of screen center (1/3 left of center)
                                let x = (mx + (mw / 2.0) - (w / 3.0)).clamp(mx, (mx + mw - w).max(mx));
                                let y = my + 4.0;
                                window.set_inner_size(LogicalSize::new(w, h));
                                window.set_outer_position(LogicalPosition::new(x, y));
                                window.set_always_on_top(pin);
                            } else {
                                window.set_inner_size(LogicalSize::new(920.0, 580.0));
                                let x = mx + ((mw - 920.0) / 2.0).max(0.0);
                                let y = my + ((mh - 580.0) / 2.0).max(0.0);
                                window.set_outer_position(LogicalPosition::new(x, y));
                                window.set_always_on_top(pin);
                            }
                            let op = cfg_arc.lock().unwrap().opacity;
                            apply_opacity(&window, op);
                            reply = Some(json!({ "ok": true }));
                        }
                        "start_drag" => {
                            let _ = window.drag_window();
                        }
                        "start_resize" => {
                            let edge = args.get("edge").and_then(|v| v.as_str()).unwrap_or("");
                            let dir = match edge {
                                "left" => Some(ResizeDirection::West),
                                "right" => Some(ResizeDirection::East),
                                "top" => Some(ResizeDirection::North),
                                "bottom" => Some(ResizeDirection::South),
                                "top-left" => Some(ResizeDirection::NorthWest),
                                "top-right" => Some(ResizeDirection::NorthEast),
                                "bottom-left" => Some(ResizeDirection::SouthWest),
                                "bottom-right" => Some(ResizeDirection::SouthEast),
                                _ => None,
                            };
                            if let Some(d) = dir {
                                let _ = window.drag_resize_window(d);
                            }
                        }
                        "toggle_maximize" => {
                            let next = !window.is_maximized();
                            window.set_maximized(next);
                            reply = Some(json!({ "maximized": next }));
                        }
                        "minimize" => window.set_minimized(true),
                        "close" => {
                            engine.stop();
                            if let Some(sd) = saved_defaults.lock().unwrap().take() {
                                let c2 = cfg_arc.lock().unwrap().clone();
                                policy::restore_defaults(sd, c2.mic.input_device.as_deref(), c2.sys.output_device.as_deref());
                            }
                            *control_flow = ControlFlow::Exit;
                        }
                        _ => {}
                    }

                    if let (Some(id), Some(data)) = (req_id, reply) {
                        let js = format!(
                            "window.__vgResolve && window.__vgResolve({id}, {});",
                            serde_json::to_string(&data).unwrap_or_else(|_| "null".into())
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if window_id == window.id() {
                    engine.stop();
                    if let Some(sd) = saved_defaults.lock().unwrap().take() {
                        let c2 = cfg_arc.lock().unwrap().clone();
                        policy::restore_defaults(sd, c2.mic.input_device.as_deref(), c2.sys.output_device.as_deref());
                    }
                    *control_flow = ControlFlow::Exit;
                } else {
                    *archive_state.lock().unwrap() = None;
                }
            }
            _ => {}
        }
    });
}
