// Derived from herdr src/protocol/render_ansi.rs and wire.rs (Apache-2.0).
const REVERSED_MODIFIER: u16 = 1 << 6;
fn underline_style_from_modifier(modifier: u16) -> u8 {
    ((modifier & 0xf000) >> 12) as u8
}
pub(crate) fn color_to_u32(color: ratatui::style::Color) -> u32 {
    match color {
        ratatui::style::Color::Reset => 0x00_00_00_00,
        ratatui::style::Color::Black => 0x00_00_00_01,
        ratatui::style::Color::Red => 0x00_00_00_02,
        ratatui::style::Color::Green => 0x00_00_00_03,
        ratatui::style::Color::Yellow => 0x00_00_00_04,
        ratatui::style::Color::Blue => 0x00_00_00_05,
        ratatui::style::Color::Magenta => 0x00_00_00_06,
        ratatui::style::Color::Cyan => 0x00_00_00_07,
        ratatui::style::Color::Gray => 0x00_00_00_08,
        ratatui::style::Color::DarkGray => 0x00_00_00_09,
        ratatui::style::Color::LightRed => 0x00_00_00_0A,
        ratatui::style::Color::LightGreen => 0x00_00_00_0B,
        ratatui::style::Color::LightYellow => 0x00_00_00_0C,
        ratatui::style::Color::LightBlue => 0x00_00_00_0D,
        ratatui::style::Color::LightMagenta => 0x00_00_00_0E,
        ratatui::style::Color::LightCyan => 0x00_00_00_0F,
        ratatui::style::Color::White => 0x00_00_00_10,
        ratatui::style::Color::Indexed(i) => 0x01_00_00_00 | (i as u32),
        ratatui::style::Color::Rgb(r, g, b) => {
            0x02_00_00_00 | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
        }
    }
}

#[inline]
fn push_u8(out: &mut Vec<u8>, mut n: u8) {
    let mut buf = [0u8; 3];
    let mut i = 3;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10);
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
pub(super) fn push_u16(out: &mut Vec<u8>, mut n: u16) {
    let mut buf = [0u8; 5];
    let mut i = 5;
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(&buf[i..]);
}

#[inline]
pub(super) fn push_cup(out: &mut Vec<u8>, x: u16, y: u16) {
    out.extend_from_slice(b"\x1b[");
    push_u16(out, y.saturating_add(1));
    out.push(b';');
    push_u16(out, x.saturating_add(1));
    out.push(b'H');
}

#[inline]
fn push_sgr_color(out: &mut Vec<u8>, val: u32, is_fg: bool) {
    match val >> 24 {
        0x00 => {
            let code: &[u8] = match (is_fg, val & 0xFF) {
                (true, 0x00) => b"39",
                (true, 0x01) => b"30",
                (true, 0x02) => b"31",
                (true, 0x03) => b"32",
                (true, 0x04) => b"33",
                (true, 0x05) => b"34",
                (true, 0x06) => b"35",
                (true, 0x07) => b"36",
                (true, 0x08) => b"37",
                (true, 0x09) => b"90",
                (true, 0x0A) => b"91",
                (true, 0x0B) => b"92",
                (true, 0x0C) => b"93",
                (true, 0x0D) => b"94",
                (true, 0x0E) => b"95",
                (true, 0x0F) => b"96",
                (true, 0x10) => b"97",
                (true, _) => b"39",
                (false, 0x00) => b"49",
                (false, 0x01) => b"40",
                (false, 0x02) => b"41",
                (false, 0x03) => b"42",
                (false, 0x04) => b"43",
                (false, 0x05) => b"44",
                (false, 0x06) => b"45",
                (false, 0x07) => b"46",
                (false, 0x08) => b"47",
                (false, 0x09) => b"100",
                (false, 0x0A) => b"101",
                (false, 0x0B) => b"102",
                (false, 0x0C) => b"103",
                (false, 0x0D) => b"104",
                (false, 0x0E) => b"105",
                (false, 0x0F) => b"106",
                (false, 0x10) => b"107",
                (false, _) => b"49",
            };
            out.extend_from_slice(code);
        }
        0x01 => {
            out.extend_from_slice(if is_fg { b"38;5;" } else { b"48;5;" });
            push_u8(out, (val & 0xFF) as u8);
        }
        0x02 => {
            out.extend_from_slice(if is_fg { b"38;2;" } else { b"48;2;" });
            push_u8(out, ((val >> 16) & 0xFF) as u8);
            out.push(b';');
            push_u8(out, ((val >> 8) & 0xFF) as u8);
            out.push(b';');
            push_u8(out, (val & 0xFF) as u8);
        }
        _ => out.extend_from_slice(if is_fg { b"39" } else { b"49" }),
    }
}

/// Writes a complete SGR escape sequence directly into `out` with zero heap
/// allocations per style transition.
#[inline]
pub(super) fn write_sgr(out: &mut Vec<u8>, fg: u32, bg: u32, modifier: u16) {
    const BOLD: u16 = 1 << 0;
    const DIM: u16 = 1 << 1;
    const ITALIC: u16 = 1 << 2;
    const UNDERLINED: u16 = 1 << 3;
    const SLOW_BLINK: u16 = 1 << 4;
    const RAPID_BLINK: u16 = 1 << 5;
    const HIDDEN: u16 = 1 << 7;
    const CROSSED_OUT: u16 = 1 << 8;

    out.extend_from_slice(b"\x1b[0");
    if modifier & BOLD != 0 {
        out.extend_from_slice(b";1");
    }
    if modifier & DIM != 0 {
        out.extend_from_slice(b";2");
    }
    if modifier & ITALIC != 0 {
        out.extend_from_slice(b";3");
    }
    if modifier & UNDERLINED != 0 {
        let code: &[u8] = match underline_style_from_modifier(modifier) {
            2 => b";4:2",
            3 => b";4:3",
            4 => b";4:4",
            5 => b";4:5",
            _ => b";4",
        };
        out.extend_from_slice(code);
    }
    if modifier & SLOW_BLINK != 0 {
        out.extend_from_slice(b";5");
    }
    if modifier & RAPID_BLINK != 0 {
        out.extend_from_slice(b";6");
    }
    if modifier & REVERSED_MODIFIER != 0 {
        out.extend_from_slice(b";7");
    }
    if modifier & HIDDEN != 0 {
        out.extend_from_slice(b";8");
    }
    if modifier & CROSSED_OUT != 0 {
        out.extend_from_slice(b";9");
    }
    out.push(b';');
    push_sgr_color(out, fg, true);
    out.push(b';');
    push_sgr_color(out, bg, false);
    out.push(b'm');
}

/// Builds a complete SGR escape sequence for a cell's style.
#[cfg(test)]
pub(super) fn build_sgr(fg: u32, bg: u32, modifier: u16) -> String {
    let mut out = Vec::with_capacity(48);
    write_sgr(&mut out, fg, bg, modifier);
    String::from_utf8(out).expect("SGR is ASCII")
}
