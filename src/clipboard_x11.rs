//! Native X11 CLIPBOARD owner/reader (no xclip/wl-copy dependency).
//!
//! Why this exists (2.4.1, Tasvir's Ctrl+V bug): egui-winit swallows
//! Ctrl+V entirely — it only emits Event::Paste when the system
//! clipboard contains non-empty *text*, and it does not emit the key
//! press either. Astro used to publish only
//! `x-special/gnome-copied-files` via xclip (which is not even
//! installed on Mint by default), so the clipboard had no text and
//! Ctrl+V never reached the app. Copy/Cut worked because those
//! events are unconditional; manual Paste worked because it does not
//! go through the keyboard.
//!
//! Fix: own the X11 selection ourselves and serve every target a
//! file manager or text field might ask for, from one owner:
//! `x-special/gnome-copied-files` (Nemo/Nautilus), `text/uri-list`,
//! `UTF8_STRING` / `text/plain;charset=utf-8` / `STRING` / `TEXT`
//! (so egui-winit's text read succeeds and Ctrl+V is delivered).

use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::COPY_DEPTH_FROM_PARENT;

pub struct Payloads {
    /// "copy\nfile://…\n" or "cut\nfile://…\n"
    pub gnome: String,
    /// "file://…\r\n" lines
    pub uri_list: String,
    /// Plain paths, one per line (what text fields / egui read).
    pub text: String,
}

fn atom(conn: &impl Connection, name: &str) -> Option<u32> {
    conn.intern_atom(false, name.as_bytes())
        .ok()?
        .reply()
        .ok()
        .map(|r| r.atom)
}

fn make_window(conn: &impl Connection, screen: usize) -> Option<u32> {
    let win = conn.generate_id().ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        win,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .ok()?;
    conn.flush().ok()?;
    Some(win)
}

/// Publish `payloads` as the X11 CLIPBOARD selection. Returns true
/// once we verifiably own the selection. The owner thread serves
/// requests until another app takes the selection (SelectionClear).
pub fn publish(payloads: Payloads) -> bool {
    if std::env::var_os("DISPLAY").is_none() {
        return false;
    }
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    std::thread::spawn(move || {
        let ok = serve(payloads, &ready_tx);
        if !ok {
            let _ = ready_tx.send(false);
        }
    });
    ready_rx
        .recv_timeout(Duration::from_millis(800))
        .unwrap_or(false)
}

fn serve(payloads: Payloads, ready_tx: &std::sync::mpsc::Sender<bool>) -> bool {
    let Ok((conn, screen)) = x11rb::connect(None) else {
        return false;
    };
    let Some(win) = make_window(&conn, screen) else {
        return false;
    };
    let (Some(clipboard), Some(targets), Some(gnome), Some(uri), Some(utf8), Some(plain), Some(string), Some(text_atom)) = (
        atom(&conn, "CLIPBOARD"),
        atom(&conn, "TARGETS"),
        atom(&conn, "x-special/gnome-copied-files"),
        atom(&conn, "text/uri-list"),
        atom(&conn, "UTF8_STRING"),
        atom(&conn, "text/plain;charset=utf-8"),
        atom(&conn, "STRING"),
        atom(&conn, "TEXT"),
    ) else {
        return false;
    };
    if conn
        .set_selection_owner(win, clipboard, x11rb::CURRENT_TIME)
        .is_err()
    {
        return false;
    }
    let _ = conn.flush();
    let owned = conn
        .get_selection_owner(clipboard)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.owner == win)
        .unwrap_or(false);
    let _ = ready_tx.send(owned);
    if !owned {
        return true; // already reported; nothing to serve
    }
    let target_list: Vec<u32> = vec![targets, gnome, uri, utf8, plain, string, text_atom];
    loop {
        let Ok(event) = conn.wait_for_event() else {
            return true;
        };
        match event {
            Event::SelectionClear(_) => return true,
            Event::SelectionRequest(req) => {
                let property = if req.property == 0 {
                    req.target
                } else {
                    req.property
                };
                let served = if req.target == targets {
                    conn.change_property32(
                        PropMode::REPLACE,
                        req.requestor,
                        property,
                        AtomEnum::ATOM,
                        &target_list,
                    )
                    .is_ok()
                } else {
                    let data: Option<&[u8]> = if req.target == gnome {
                        Some(payloads.gnome.as_bytes())
                    } else if req.target == uri {
                        Some(payloads.uri_list.as_bytes())
                    } else if req.target == utf8 || req.target == plain || req.target == text_atom {
                        Some(payloads.text.as_bytes())
                    } else if req.target == string {
                        // STRING is Latin-1; paths are usually ASCII.
                        Some(payloads.text.as_bytes())
                    } else {
                        None
                    };
                    match data {
                        Some(bytes) => conn
                            .change_property8(
                                PropMode::REPLACE,
                                req.requestor,
                                property,
                                req.target,
                                bytes,
                            )
                            .is_ok(),
                        None => false,
                    }
                };
                let notify = x11rb::protocol::xproto::SelectionNotifyEvent {
                    response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: req.time,
                    requestor: req.requestor,
                    selection: req.selection,
                    target: req.target,
                    property: if served { property } else { 0 },
                };
                let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                let _ = conn.flush();
            }
            _ => {}
        }
    }
}

/// Read one target from the X11 CLIPBOARD selection, with a timeout.
pub fn read(target_name: &str) -> Option<String> {
    if std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    let (conn, screen) = x11rb::connect(None).ok()?;
    let win = make_window(&conn, screen)?;
    let clipboard = atom(&conn, "CLIPBOARD")?;
    let target = atom(&conn, target_name)?;
    let prop = atom(&conn, "ASTRO_CLIPBOARD_READ")?;
    conn.convert_selection(win, clipboard, target, prop, x11rb::CURRENT_TIME)
        .ok()?;
    conn.flush().ok()?;
    let deadline = Instant::now() + Duration::from_millis(900);
    loop {
        match conn.poll_for_event() {
            Ok(Some(Event::SelectionNotify(n))) => {
                if n.property == 0 {
                    return None;
                }
                let reply = conn
                    .get_property(true, win, prop, AtomEnum::ANY, 0, 1_000_000)
                    .ok()?
                    .reply()
                    .ok()?;
                if reply.value.is_empty() {
                    return None;
                }
                return Some(String::from_utf8_lossy(&reply.value).into_owned());
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            Err(_) => return None,
        }
    }
}
