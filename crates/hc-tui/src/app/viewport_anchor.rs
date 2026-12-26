//! Width-independent viewport anchor engine (Layers 1 & 2, serde-ready for
//! Layer 3 cross-client sync).
//!
//! Preserves a scrolled-up reader's logical position across:
//! - In-place column reflows (`SizeControl` / `Resize`), backing up Ghostty's
//!   `viewport_pin` if a transient foreign resize collapses `.pin` into `.active`.
//! - Local VT replacements (`Staging::Cold` reconnects, two-phase remote history
//!   backfill promotion, LRU re-opens).
//!
//! Uses stable 64-bit FNV-1a hashing so anchors remain valid across processes
//! and device architectures.

use hc_vt::{ScreenLineRow, Vt, codepoint_width};
use serde::{Deserialize, Serialize};

/// Maximum physical rows scanned on either side of a target row to unwrap a
/// single logical line.
const MAX_WRAP_SPAN: usize = 64;
/// Minimum radius (in physical rows) around `center_ratio * total` when
/// searching a replacement VT for the anchored logical line.
const MIN_SEARCH_RADIUS: usize = 200;
/// Maximum prefix length stored for approximate/prefix fallback matching.
const PREFIX_MAX_CHARS: usize = 64;

/// Width-independent description of where a viewer is positioned in a pane's
/// scrollback buffer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum ViewportAnchor {
    /// Following the live bottom (Ghostty `.active`).
    Tail,
    /// Pinned at a semantic logical line inside the buffer.
    Pinned {
        /// Normalized viewport center `(top + len / 2.0) / total` in `[0.0, 1.0]`.
        center_ratio: f64,
        /// Stable FNV-1a hash of the trimmed logical line containing `top`.
        logical_line_hash: u64,
        /// Leading UTF-8 sample (up to 64 chars) of the trimmed logical line.
        logical_line_prefix: String,
        /// UTF-8 character offset from the start of the logical line to the
        /// first cell of the viewport's top row.
        char_offset_in_line: usize,
        /// Stable hashes of the immediately preceding and following logical
        /// lines, disambiguating repeated separator lines (e.g. `---`, `}`).
        neighbor_hashes: (Option<u64>, Option<u64>),
        /// Owning terminal incarnation `(created_ms, pid)` to prevent matching
        /// a restarted process at the same address.
        incarnation: Option<(u64, Option<u32>)>,
        /// Timestamp (epoch ms) when the user settled at this anchor.
        updated_ms: u64,
    },
}

/// Stable 64-bit FNV-1a hash (independent of Rust `RandomState`).
pub(crate) fn fnv1a_64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in text.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Unwrapped logical line reconstructed from consecutive physical rows.
#[derive(Debug, Clone)]
struct LogicalLine {
    start_row: usize,
    phys_rows: usize,
    trimmed: String,
    hash: u64,
}

fn unwrap_window(window_start: usize, rows: &[ScreenLineRow]) -> Vec<LogicalLine> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rows.len() {
        let start = i;
        let mut text = String::new();
        text.push_str(&rows[i].text);
        let mut soft = rows[i].soft_wrapped;
        i += 1;
        while soft && i < rows.len() {
            text.push_str(&rows[i].text);
            soft = rows[i].soft_wrapped;
            i += 1;
        }
        let trimmed = text.trim_end_matches(' ').to_owned();
        let hash = fnv1a_64(&trimmed);
        out.push(LogicalLine {
            start_row: window_start + start,
            phys_rows: i - start,
            trimmed,
            hash,
        });
    }
    out
}

fn char_prefix(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Captures a width-independent anchor for `vt`'s current viewport position.
/// Returns `None` if scrollbar or screen geometry cannot be read.
pub(crate) fn capture_anchor(
    vt: &Vt,
    incarnation: Option<(u64, Option<u32>)>,
    now_ms: u64,
) -> Option<ViewportAnchor> {
    let bar = vt.scrollbar()?;
    if bar.total <= bar.len || bar.offset.saturating_add(bar.len) >= bar.total {
        return Some(ViewportAnchor::Tail);
    }
    capture_row_anchor(
        vt,
        bar.offset as usize,
        bar.total as usize,
        bar.len as usize,
        incarnation,
        now_ms,
    )
}

/// Captures an anchor centered on an explicit physical screen row (also used
/// to remap Copy Mode's cursor across VT replacement or resize).
pub(crate) fn capture_row_anchor(
    vt: &Vt,
    target_row: usize,
    total: usize,
    len: usize,
    incarnation: Option<(u64, Option<u32>)>,
    now_ms: u64,
) -> Option<ViewportAnchor> {
    if total == 0 {
        return Some(ViewportAnchor::Tail);
    }
    let clamped_row = target_row.min(total.saturating_sub(1));
    let center_ratio = ((clamped_row as f64 + (len as f64) / 2.0) / (total as f64)).clamp(0.0, 1.0);
    let win_start = clamped_row.saturating_sub(MAX_WRAP_SPAN);
    let win_end = clamped_row.saturating_add(MAX_WRAP_SPAN + 1).min(total);
    let rows = vt.screen_line_window(win_start, win_end).ok()?;
    if rows.is_empty() {
        return None;
    }
    let rel = clamped_row.saturating_sub(win_start).min(rows.len() - 1);
    let mut line_start = rel;
    while line_start > 0 && rows[line_start].wrap_continuation {
        line_start -= 1;
    }
    let mut line_end = rel;
    while line_end + 1 < rows.len() && rows[line_end].soft_wrapped {
        line_end += 1;
    }
    let mut char_offset_in_line = 0usize;
    let mut full = String::new();
    for (idx, row) in rows[line_start..=line_end].iter().enumerate() {
        if line_start + idx == rel {
            char_offset_in_line = full.chars().count();
        }
        full.push_str(&row.text);
    }
    let trimmed = full.trim_end_matches(' ');
    let logical_line_hash = fnv1a_64(trimmed);
    let logical_line_prefix = char_prefix(trimmed, PREFIX_MAX_CHARS);

    let prev_hash = if line_start > 0 {
        let mut ps = line_start - 1;
        while ps > 0 && rows[ps].wrap_continuation {
            ps -= 1;
        }
        let mut ptext = String::new();
        for row in &rows[ps..line_start] {
            ptext.push_str(&row.text);
        }
        Some(fnv1a_64(ptext.trim_end_matches(' ')))
    } else {
        None
    };
    let next_hash = if line_end + 1 < rows.len() {
        let ns = line_end + 1;
        let mut ne = ns;
        while ne + 1 < rows.len() && rows[ne].soft_wrapped {
            ne += 1;
        }
        let mut ntext = String::new();
        for row in &rows[ns..=ne] {
            ntext.push_str(&row.text);
        }
        Some(fnv1a_64(ntext.trim_end_matches(' ')))
    } else {
        None
    };

    Some(ViewportAnchor::Pinned {
        center_ratio,
        logical_line_hash,
        logical_line_prefix,
        char_offset_in_line,
        neighbor_hashes: (prev_hash, next_hash),
        incarnation,
        updated_ms: now_ms,
    })
}

/// Computes the physical sub-row index inside a wrapped logical line matching
/// `char_offset` characters at terminal width `cols`.
fn wrapped_sub_row(text: &str, char_offset: usize, cols: u16, phys_rows: usize) -> usize {
    let cols = usize::from(cols.max(1));
    if char_offset == 0 || phys_rows <= 1 {
        return 0;
    }
    let mut row = 0usize;
    let mut col = 0usize;
    for ch in text.chars().take(char_offset) {
        let w = codepoint_width(ch as u32).max(1) as usize;
        if col + w > cols {
            row += 1;
            col = 0;
        }
        col += w;
        if col >= cols {
            row += 1;
            col = 0;
        }
    }
    row.min(phys_rows.saturating_sub(1))
}

/// Checks whether `lines[idx]` is the leading physical row of a hard-wrapped
/// replay matching `prefix` (for example, when a narrow client receives
/// core-wrapped history with `soft_wrapped = false`).
fn hard_wrapped_prefix_match(
    lines: &[LogicalLine],
    idx: usize,
    prefix: &str,
    cols: usize,
) -> Option<i32> {
    let head = lines[idx].trimmed.as_str();
    if prefix.is_empty() || head.chars().count() < 8 || !prefix.starts_with(head) {
        return None;
    }
    let mut rem = prefix[head.len()..].trim_start();
    // Case A: confirm continuation across up to 8 following physical rows.
    for next in lines.iter().skip(idx + 1).take(8) {
        if rem.is_empty() {
            break;
        }
        let seg = next.trimmed.as_str();
        if seg.is_empty() {
            break;
        }
        if rem.starts_with(seg) {
            rem = rem[seg.len()..].trim_start();
        } else if seg.starts_with(rem) {
            rem = "";
            break;
        } else {
            break;
        }
    }
    if rem.is_empty() {
        return Some(50);
    }
    // Case B: single truncated row near the column edge (e.g. at window end).
    let width: usize = head
        .chars()
        .map(|ch| codepoint_width(ch as u32).max(1) as usize)
        .sum();
    if width >= cols.saturating_sub(4).max(12) {
        return Some(25);
    }
    None
}

/// Resolves `anchor` to a target physical top-row index inside `vt` without
/// mutating scroll state. Returns `None` when `anchor` is `Tail` or the buffer
/// has no scrollback.
pub(crate) fn resolve_anchor_row(vt: &Vt, anchor: &ViewportAnchor) -> Option<usize> {
    let ViewportAnchor::Pinned {
        center_ratio,
        logical_line_hash,
        logical_line_prefix,
        char_offset_in_line,
        neighbor_hashes,
        ..
    } = anchor
    else {
        return None;
    };
    let bar = vt.scrollbar()?;
    let total = bar.total as usize;
    let len = bar.len as usize;
    if total == 0 {
        return None;
    }
    let (cols, _) = vt.size().ok()?;
    let est_center = (*center_ratio * total as f64).round() as usize;
    let est_top = est_center.saturating_sub(len / 2);
    let radius = ((total as f64 * 0.25) as usize).max(MIN_SEARCH_RADIUS);
    let win_start = est_center.saturating_sub(radius);
    let win_end = est_center.saturating_add(radius + 1).min(total);
    let Ok(rows) = vt.screen_line_window(win_start, win_end) else {
        return Some(est_top);
    };
    let lines = unwrap_window(win_start, &rows);
    let mut best: Option<(i32, usize, usize)> = None; // (score, distance, target_row)
    for (idx, line) in lines.iter().enumerate() {
        let mut score = 0i32;
        if line.hash == *logical_line_hash {
            score += 100;
        } else if !logical_line_prefix.is_empty() && line.trimmed.starts_with(logical_line_prefix) {
            score += 30;
        } else if let Some(wrapped_score) =
            hard_wrapped_prefix_match(&lines, idx, logical_line_prefix, cols as usize)
        {
            score += wrapped_score;
        } else {
            continue;
        }
        let prev = idx.checked_sub(1).map(|p| lines[p].hash);
        let next = lines.get(idx + 1).map(|n| n.hash);
        if neighbor_hashes.0.is_some() && prev == neighbor_hashes.0 {
            score += 40;
        }
        if neighbor_hashes.1.is_some() && next == neighbor_hashes.1 {
            score += 40;
        }
        let sub_row = wrapped_sub_row(&line.trimmed, *char_offset_in_line, cols, line.phys_rows);
        let target_row = line.start_row.saturating_add(sub_row);
        let dist = target_row.abs_diff(est_top);
        let replace = match best {
            None => true,
            Some((best_score, best_dist, _)) => {
                score > best_score || (score == best_score && dist < best_dist)
            }
        };
        if replace {
            best = Some((score, dist, target_row));
        }
    }
    Some(best.map(|(_, _, row)| row).unwrap_or(est_top))
}

/// Restores `vt`'s viewport to `anchor`. Returns `true` when applied (or
/// `Tail` bottom-snap ran), `false` when the buffer is still too short to pin.
pub(crate) fn restore_anchor(vt: &mut Vt, anchor: &ViewportAnchor) -> bool {
    match anchor {
        ViewportAnchor::Tail => {
            vt.scroll_to_bottom();
            true
        }
        ViewportAnchor::Pinned { .. } => {
            let Some(bar) = vt.scrollbar() else {
                return false;
            };
            if bar.total <= bar.len {
                vt.scroll_to_bottom();
                return false;
            }
            let max_top = (bar.total - bar.len) as usize;
            let Some(target_top) = resolve_anchor_row(vt, anchor) else {
                return false;
            };
            if target_top >= max_top {
                vt.scroll_to_bottom();
            } else {
                vt.scroll_to_row(target_top);
            }
            true
        }
    }
}

/// Whether `anchor` may be applied to a terminal with `current` incarnation.
pub(crate) fn matches_incarnation(
    anchor: &ViewportAnchor,
    current: Option<(u64, Option<u32>)>,
) -> bool {
    match anchor {
        ViewportAnchor::Tail => true,
        ViewportAnchor::Pinned { incarnation, .. } => match (incarnation, current) {
            (Some(a), Some(b)) => a == &b,
            _ => true,
        },
    }
}

#[cfg(test)]
#[path = "viewport_anchor_tests.rs"]
mod tests;
