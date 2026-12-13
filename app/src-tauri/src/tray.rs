//! Tray icon, its menu and the OS login item: the pieces that make the app
//! reachable without a window, including close-to-tray and the autostart sync
//! the settings screen writes through.
//!
//! The menu also carries the recent gateway events (a DLP finding, a tripped
//! limit, a refused key): a desktop notification cannot be clicked (tauri's
//! action API is mobile-only), so the tray item is the one click from "told"
//! to "looking" — it opens the app and deep-links where the event lives.

use std::sync::atomic::Ordering;
use std::sync::Mutex;

use tauri::{Emitter, Manager};

// ── Tray / autostart (tech.md §3 P1: tray + close-to-tray + launch at login) ──

/// Sync the persisted autostart setting to the OS login items.
///
/// Only writes when it actually differs. Registering a login item rewrites its
/// plist, and macOS announces every rewrite with a "Background Items Added"
/// notice — so calling `enable()` on a launch that is *already* launched by
/// that item, and again on every settings save (the whole object round-trips,
/// the field with it), turns one registration into a stream of them.
///
/// Failures stay silent; the next launch realigns.
///
/// # The check is on the flag, not on the path
///
/// `is_enabled` answers "is there a login item", not "does it point at *this*
/// executable" — and the plugin records a path when it registers one. So an
/// item that names a binary this app no longer is still reads as enabled, this
/// returns early, and it never gets corrected.
///
/// That is not hypothetical: the 0.1.9 rename made the app's executable
/// `kiwano-app`, and on Windows an install whose *Launch at login* was already
/// on kept a registry entry naming the old `kiwano.exe` — now the name of the
/// command-line client, and a different program entirely. The consequence is an
/// old copy of the app starting at login. There is no self-heal, deliberately:
/// rewriting the item on every launch is the macOS "Background Items Added"
/// spam this early return exists to avoid, and comparing registered paths is
/// platform-specific work the plugin does not expose. The CHANGELOG tells
/// affected users to reinstall once or toggle the setting, which does rewrite
/// it.
pub(crate) fn sync_autostart(app: &tauri::AppHandle, enabled: bool) {
    use tauri_plugin_autostart::ManagerExt;
    let mgr = app.autolaunch();
    if mgr.is_enabled().is_ok_and(|current| current == enabled) {
        return;
    }
    let _ = if enabled { mgr.enable() } else { mgr.disable() };
}

/// One recent gateway event, as the tray shows it: the display line and the
/// deep-link the item carries (`#dashboard/log/7`, `#providers`, …).
#[derive(Debug, Clone)]
pub(crate) struct TrayEvent {
    pub label: String,
    pub link: String,
}

/// The recent events the tray menu shows, newest first, capped — a menu is not
/// a log, and five lines is where "recent" stops being true.
const TRAY_EVENT_CAP: usize = 5;

pub(crate) static TRAY_EVENTS: Mutex<Vec<TrayEvent>> = Mutex::new(Vec::new());

/// Record a gateway event for the tray, and rebuild the menu around it.
///
/// Called from the event bridge on every typed event. The label is the
/// gateway's own note line (rule names, never matched values) or the reason
/// text; `link` is the deep-link the webview navigates to.
pub(crate) fn refresh_with_event<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    payload: &str,
) -> tauri::Result<()> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
        return Ok(());
    };
    let (label, link) = match v["kind"].as_str() {
        Some("dlp_finding") => (
            format!(
                "Credential: {} — {}",
                v["note"].as_str().unwrap_or("finding"),
                v["agent"].as_str().unwrap_or("agent")
            ),
            format!("#dashboard/log/{}", v["log_id"].as_i64().unwrap_or(0)),
        ),
        Some("limit_hit") => (
            format!("Limit reached: {}", v["reason"].as_str().unwrap_or("")),
            "#dashboard".to_string(),
        ),
        Some("limit_cleared") => (
            format!("Limit cleared: {}", v["provider_id"].as_str().unwrap_or("")),
            "#dashboard".to_string(),
        ),
        _ => return Ok(()), // usage ticks and unknown kinds do not surface here
    };

    let link_clone = link.clone();
    // A poisoned mutex means some earlier holder panicked; the vector itself is
    // just strings, still readable. Recovering rather than aborting: this runs on
    // the gateway event bridge, and with `panic = "abort"` an `.expect` here would
    // take the app down for a menu line.
    let mut events = TRAY_EVENTS.lock().unwrap_or_else(|e| e.into_inner());
    // The same fact re-delivered after a reconnect replaces its old line
    // rather than stacking a duplicate.
    events.retain(|e| e.link != link_clone);
    events.insert(0, TrayEvent { label, link });
    events.truncate(TRAY_EVENT_CAP);
    let snapshot = events.clone();
    drop(events);

    if let Some(tray) = app.tray_by_id("kiwano-tray") {
        if let Some(state) = app.try_state::<crate::state::AppState>() {
            tray.set_menu(Some(tray_menu(
                app,
                state.data_port,
                None,
                Some(&snapshot),
            )?))?;
        }
    }
    Ok(())
}

/// Tray menu. `update` adds an entry naming the version the silent check found:
/// tauri-plugin-notification exposes no click callback on desktop (its action
/// API is mobile-only), so the notification can only inform — the tray item is
/// what turns "an update exists" into one click. The `events` entries work the
/// same way for gateway events, which the same plugin limitation keeps
/// clickless as notifications.
fn tray_menu<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    data_port: u16,
    update: Option<&str>,
    events: Option<&[TrayEvent]>,
) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};

    let open = MenuItem::with_id(app, "open", "Open Kiwano", true, None::<&str>)?;
    let gw = MenuItem::with_id(
        app,
        "gateway",
        format!("Gateway :{data_port}"),
        false,
        None::<&str>,
    )?;
    let sep = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;

    let mut items: Vec<&dyn tauri::menu::IsMenuItem<R>> = vec![&open, &gw, &sep];

    // Recent events, each its own item and its own deep-link. Enabled because
    // clicking is the whole point; a stale fact stays visible until replaced —
    // the tray is the "what have I missed", not a live status.
    let event_items: Vec<MenuItem<R>> = match events {
        Some(list) if !list.is_empty() => list
            .iter()
            .map(|e| {
                MenuItem::with_id(
                    app,
                    format!("goto:{}", e.link),
                    e.label.clone(),
                    true,
                    None::<&str>,
                )
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => Vec::new(),
    };
    if !event_items.is_empty() {
        items.push(&event_items[0]);
        for item in event_items.iter().skip(1) {
            items.push(item);
        }
        items.push(&sep2);
    }

    let upd = match update {
        Some(v) => Some(MenuItem::with_id(
            app,
            "update",
            format!("Update to {v}…"),
            true,
            None::<&str>,
        )?),
        None => None,
    };
    if let Some(u) = upd.as_ref() {
        items.push(u);
    }
    let quit = MenuItem::with_id(app, "quit", "Quit Kiwano", true, None::<&str>)?;
    items.push(&quit);
    Menu::with_items(app, &items)
}

/// Rebuild the tray menu, e.g. after the startup check found an update.
pub(crate) fn refresh_tray<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    data_port: u16,
    update: Option<&str>,
) -> tauri::Result<()> {
    if let Some(tray) = app.tray_by_id("kiwano-tray") {
        let events = TRAY_EVENTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        tray.set_menu(Some(tray_menu(app, data_port, update, Some(&events))?))?;
    }
    Ok(())
}

/// macOS: the Dock tile that goes with the window, and comes back with it.
///
/// A window hidden with `Accessory` keeps the process and its status item but
/// loses the Dock tile and the app menu — which is what "closed" should look
/// like for a tray app; a hidden window with a tile still in the Dock reads as
/// an app that is somehow both running and gone. The policy belongs to the
/// running process, not the window, so it has to be handed back *before* the
/// window is shown: an `Accessory` app can put a window on screen, but it
/// would arrive without a Dock tile and without its menu bar (Cmd-Q included).
///
/// This maps to `NSApplication.setActivationPolicy`, the same pair Electron's
/// `app.dock.hide()` / `show()` drive. tao's `set_dock_visibility` is the older
/// route (`TransformProcessType` to UIElement) and deliberately ignores a hide
/// called within a second of a show, so a quick close-after-open would leave
/// the tile behind — exactly the complaint this fixes.
#[cfg(target_os = "macos")]
pub(crate) fn set_dock_tile<R: tauri::Runtime>(app: &tauri::AppHandle<R>, visible: bool) {
    let policy = if visible {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    };
    if let Err(error) = app.set_activation_policy(policy) {
        tracing::warn!(%error, visible, "could not change the macOS activation policy");
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn set_dock_tile<R: tauri::Runtime>(_app: &tauri::AppHandle<R>, _visible: bool) {}

pub(crate) fn show_main<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    // Back into the Dock first: the window becomes key and orders front below,
    // and on macOS that activation is what the policy is attached to.
    set_dock_tile(app, true);
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

pub(crate) fn setup_tray(app: &tauri::App, data_port: u16) -> tauri::Result<()> {
    use tauri::tray::TrayIconBuilder;

    let menu = tray_menu(app.handle(), data_port, None, None)?;

    TrayIconBuilder::with_id("kiwano-tray")
        .icon(app.default_window_icon().expect("bundle icon").clone())
        .tooltip(format!("Kiwano — local gateway :{data_port}"))
        .menu(&menu)
        .on_menu_event(|app, event| {
            let id = event.id.as_ref().to_string();
            if let Some(link) = id.strip_prefix("goto:") {
                // Deep-link: open the window and hand the webview the link to
                // navigate — the same route the in-app banners deep-link to.
                show_main(app);
                let _ = app.emit("open-gateway-event", link.to_string());
                return;
            }
            match id.as_str() {
                "open" => show_main(app),
                "update" => {
                    // The About block reads the pending update on mount, so landing
                    // on Settings is enough to show it.
                    show_main(app);
                    let _ = app.emit("open-settings", ());
                }
                "quit" => app.exit(0),
                _ => {}
            }
        })
        .build(app)?;
    Ok(())
}

/// Stop the gateway on the way out of the app, unless this exit is an update
/// relaunch.
///
/// Called from `RunEvent::Exit` — the one signal every way out goes through.
/// macOS's Cmd-Q and the Dock's Quit do not produce `ExitRequested` at all
/// (AppKit terminates the process and tao reports only `Exit`), so hooking the
/// exit there is what makes "quit" mean the same thing however it was reached.
///
/// Quit is the gesture that means everything stops. Closing the window keeps
/// the gateway serving (`settings.minimizeToTray`) — an agent pointed at the
/// local port must keep working while the app is not on screen — but a Quit
/// that left a daemon behind also leaves a Kiwano entry in the Dock (macOS
/// keeps it for a process the app spawned), with no tray item and no window
/// through which to stop it.
///
/// `/shutdown` rather than a signal: it is the graceful path that checkpoints
/// the database's write-ahead log and removes the socket, and it reaches a
/// gateway that was adopted rather than spawned — there is no child handle to
/// kill. `sidecar::restart` explains why there is no signal fallback.
///
/// Runs synchronously: the process is already on its way out, there is nothing
/// left for the event loop to do, and returning early is how a quit leaves the
/// daemon running — the exact failure this exists to prevent. The watchdog
/// thread would otherwise see the gap and respawn the gateway, so `shutting_down`
/// is set first and checked there.
pub(crate) fn stop_gateway_on_exit<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    let Some(state) = app.try_state::<crate::state::AppState>() else {
        return;
    };
    if state.restarting.load(Ordering::SeqCst) {
        // The updater started the new build and exits: that build adopts or
        // replaces the gateway itself, and stopping it here would race it.
        return;
    }
    if state.shutting_down.swap(true, Ordering::SeqCst) {
        return;
    }
    if !kiwano_core::sidecar::request_shutdown(&state.admin) {
        // Nothing answered, or the token was refused. There is nothing left to
        // stop over this plane; the doc on `sidecar::restart` says why a signal
        // is not a fallback worth having.
        tracing::warn!(
            admin = %state.admin.describe(),
            "the gateway did not acknowledge shutdown; exiting without it"
        );
    }
}
