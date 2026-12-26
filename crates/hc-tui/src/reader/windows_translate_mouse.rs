//! Win32 `MOUSE_EVENT_RECORD` translation and motion/drag coalescing.

use super::*;

impl WindowsTranslator {
    /// Translates one Win32 `MOUSE_EVENT_RECORD` relative to `viewport_origin`.
    pub(in crate::reader) fn translate_mouse(
        &mut self,
        mouse: WinMouseRecord,
        viewport_origin: (u16, u16),
    ) -> Vec<MouseInput> {
        let col = mouse.x.saturating_sub(viewport_origin.0);
        let row = mouse.y.saturating_sub(viewport_origin.1);
        let mods = Self::windows_key_modifiers(mouse.control_key_state);
        let make = |kind| MouseInput {
            kind,
            col,
            row,
            mods,
            sgr_position: None,
        };

        let buttons = MouseButtons {
            left: (mouse.button_state & FROM_LEFT_1ST_BUTTON_PRESSED) != 0,
            right: (mouse.button_state & RIGHTMOST_BUTTON_PRESSED) != 0,
            middle: (mouse.button_state & FROM_LEFT_2ND_BUTTON_PRESSED) != 0,
        };

        if (mouse.event_flags & MOUSE_WHEELED) != 0 {
            let kind = if (mouse.button_state as i32) < 0 {
                MouseEventKind::ScrollDown
            } else {
                MouseEventKind::ScrollUp
            };
            return vec![make(kind)];
        }
        if (mouse.event_flags & MOUSE_HWHEELED) != 0 {
            let kind = if (mouse.button_state as i32) < 0 {
                MouseEventKind::ScrollLeft
            } else {
                MouseEventKind::ScrollRight
            };
            return vec![make(kind)];
        }
        if (mouse.event_flags & MOUSE_MOVED) != 0 {
            let kind = if buttons.left {
                MouseEventKind::Drag(MouseButton::Left)
            } else if buttons.right {
                MouseEventKind::Drag(MouseButton::Right)
            } else if buttons.middle {
                MouseEventKind::Drag(MouseButton::Middle)
            } else {
                MouseEventKind::Moved
            };
            self.mouse_buttons = buttons;
            return vec![make(kind)];
        }

        let prev = self.mouse_buttons;
        self.mouse_buttons = buttons;
        let mut out = Vec::new();
        for (was, now, button) in [
            (prev.left, buttons.left, MouseButton::Left),
            (prev.right, buttons.right, MouseButton::Right),
            (prev.middle, buttons.middle, MouseButton::Middle),
        ] {
            if !was && now {
                out.push(make(MouseEventKind::Down(button)));
            } else if was && !now {
                out.push(make(MouseEventKind::Up(button)));
            }
        }
        out
    }
}

/// Returns `true` when `next` can replace `prev` in-place while coalescing
/// high-frequency Windows OpenConsole motion/drag events.
pub(in crate::reader) fn mouse_motion_can_replace(prev: MouseInput, next: MouseInput) -> bool {
    if prev.mods != next.mods {
        return false;
    }
    matches!(
        (prev.kind, next.kind),
        (MouseEventKind::Moved, MouseEventKind::Moved)
    ) || matches!(
        (prev.kind, next.kind),
        (MouseEventKind::Drag(a), MouseEventKind::Drag(b)) if a == b
    )
}

/// Enqueues a translated mouse event into `pending`, coalescing consecutive
/// matching `Moved` / `Drag` events in place and dropping exact zero-movement
/// duplicates of `last_sent_mouse` when `pending` is empty.
pub(in crate::reader) fn push_coalesced_mouse(
    pending: &mut std::collections::VecDeque<crate::raw_events::Decoded>,
    incoming: MouseInput,
    last_sent_mouse: &mut Option<MouseInput>,
) {
    use crate::raw_events::Decoded;
    let is_motion = matches!(
        incoming.kind,
        MouseEventKind::Moved | MouseEventKind::Drag(_)
    );
    if is_motion {
        if let Some(Decoded::Ui(UiEvent::Mouse(prev))) = pending.back_mut()
            && mouse_motion_can_replace(*prev, incoming)
        {
            *prev = incoming;
            return;
        }
        if pending.is_empty() && *last_sent_mouse == Some(incoming) {
            return;
        }
    } else {
        *last_sent_mouse = None;
    }
    pending.push_back(Decoded::Ui(UiEvent::Mouse(incoming)));
}
