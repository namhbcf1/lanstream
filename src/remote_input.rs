//! Windows `SendInput` injector for remote mouse & keyboard control from Máy 2 / TP Controller.
//! Maps normalized `[0..=65535]` coordinates onto the captured display rectangle inside the
//! Windows virtual desktop (including multi-monitor layouts with negative origins).

use std::mem::size_of;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::direct::RemoteInputEvent;

/// Maps normalized `[0..=65535]` coordinates relative to `display_rect` `(left, top, right, bottom)`
/// into Windows `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` coordinates `[0..=65535]`.
pub fn map_display_norm_to_vdesk(
    x_norm: u16,
    y_norm: u16,
    display_rect: (i32, i32, i32, i32),
    vdesk_rect: (i32, i32, i32, i32),
) -> (i32, i32) {
    let (dl, dt, dr, db) = display_rect;
    let dw = (dr - dl).max(1) as f64;
    let dh = (db - dt).max(1) as f64;
    let px = (dl as f64) + (x_norm as f64 / 65535.0) * (dw - 1.0).max(0.0);
    let py = (dt as f64) + (y_norm as f64 / 65535.0) * (dh - 1.0).max(0.0);

    let (vl, vt, vw, vh) = vdesk_rect;
    let v_w = vw.max(1) as f64;
    let v_h = vh.max(1) as f64;
    let ax = (((px - vl as f64) * 65535.0) / (v_w - 1.0).max(1.0)).round() as i32;
    let ay = (((py - vt as f64) * 65535.0) / (v_h - 1.0).max(1.0)).round() as i32;
    (ax.clamp(0, 65535), ay.clamp(0, 65535))
}

fn mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn is_extended_vk(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x28 // PageUp/Down, End, Home, Left/Up/Right/Down
            | 0x2D  // Insert
            | 0x2E  // Delete
            | 0x5B  // LWin
            | 0x5C  // RWin
            | 0x5D  // Apps
            | 0x6F  // Divide
            | 0xA3  // RCtrl
            | 0xA5  // RAlt
    )
}

pub fn inject_remote_input(ev: &RemoteInputEvent, display_rect: Option<(i32, i32, i32, i32)>) {
    let mut batch: Vec<INPUT> = Vec::with_capacity(8);
    match ev {
        RemoteInputEvent::MouseMoveAbs { x_norm, y_norm } => unsafe {
            let vl = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vt = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(GetSystemMetrics(SM_CXSCREEN)).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(GetSystemMetrics(SM_CYSCREEN)).max(1);
            let drect = display_rect.unwrap_or((vl, vt, vl + vw, vt + vh));
            let (ax, ay) = map_display_norm_to_vdesk(*x_norm, *y_norm, drect, (vl, vt, vw, vh));
            batch.push(mouse_input(
                ax,
                ay,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ));
        },
        RemoteInputEvent::MouseMoveRel { dx, dy } => {
            batch.push(mouse_input(*dx as i32, *dy as i32, 0, MOUSEEVENTF_MOVE));
        }
        RemoteInputEvent::MouseButton { button, down } => {
            let (flag, data) = match (*button, *down) {
                (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (3, true) => (MOUSEEVENTF_XDOWN, 1),
                (3, false) => (MOUSEEVENTF_XUP, 1),
                (4, true) => (MOUSEEVENTF_XDOWN, 2),
                (4, false) => (MOUSEEVENTF_XUP, 2),
                _ => return,
            };
            batch.push(mouse_input(0, 0, data, flag));
        }
        RemoteInputEvent::MouseWheel { delta_y, delta_x } => {
            if *delta_y != 0 {
                batch.push(mouse_input(0, 0, (*delta_y as i32) as u32, MOUSEEVENTF_WHEEL));
            }
            if *delta_x != 0 {
                batch.push(mouse_input(0, 0, (*delta_x as i32) as u32, MOUSEEVENTF_HWHEEL));
            }
        }
        RemoteInputEvent::Key {
            vk,
            scan,
            down,
            extended,
        } => {
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if *extended || is_extended_vk(*vk) {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !*down {
                flags |= KEYEVENTF_KEYUP;
            }
            batch.push(key_input(*vk, *scan, flags));
        }
        RemoteInputEvent::UnicodeChar { ch, down } => {
            let mut flags = KEYEVENTF_UNICODE;
            if !*down {
                flags |= KEYEVENTF_KEYUP;
            }
            batch.push(key_input(0, *ch, flags));
        }
        RemoteInputEvent::KeyCombo { vks } => {
            let keys: Vec<u16> = vks.iter().copied().take(6).collect();
            for &vk in &keys {
                let mut flags = KEYBD_EVENT_FLAGS(0);
                if is_extended_vk(vk) {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                batch.push(key_input(vk, 0, flags));
            }
            for &vk in keys.iter().rev() {
                let mut flags = KEYEVENTF_KEYUP;
                if is_extended_vk(vk) {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                batch.push(key_input(vk, 0, flags));
            }
        }
    }
    if !batch.is_empty() {
        unsafe {
            let _ = SendInput(&batch, size_of::<INPUT>() as i32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_display_norm_handles_single_and_multi_monitor() {
        // Single 1920x1080 display.
        let single = (0, 0, 1920, 1080);
        let vs = (0, 0, 1920, 1080);
        assert_eq!(map_display_norm_to_vdesk(0, 0, single, vs), (0, 0));
        assert_eq!(map_display_norm_to_vdesk(65535, 65535, single, vs), (65535, 65535));
        let (mx, my) = map_display_norm_to_vdesk(32768, 32768, single, vs);
        assert!((32700..=32850).contains(&mx));
        assert!((32700..=32850).contains(&my));

        // Secondary 1920x1080 monitor placed to the right of a 1920x1080 primary.
        let right = (1920, 0, 3840, 1080);
        let v_wide = (0, 0, 3840, 1080);
        let (rx0, ry0) = map_display_norm_to_vdesk(0, 0, right, v_wide);
        assert!((32700..=32800).contains(&rx0));
        assert_eq!(ry0, 0);
        assert_eq!(map_display_norm_to_vdesk(65535, 65535, right, v_wide), (65535, 65535));

        // Secondary 1920x1080 monitor placed to the LEFT (negative X origin).
        let left = (-1920, 0, 0, 1080);
        let v_neg = (-1920, 0, 3840, 1080);
        assert_eq!(map_display_norm_to_vdesk(0, 0, left, v_neg), (0, 0));
        let (lx1, _) = map_display_norm_to_vdesk(65535, 0, left, v_neg);
        assert!((32700..=32800).contains(&lx1));
    }
}
