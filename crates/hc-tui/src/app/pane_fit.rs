//! Explicit size takeover without placing a notice over program output.
use super::{App, Mode};
use crate::chrome::mobile::{MOBILE_BUTTON_WIDTH, MOBILE_STATUS_MIN};
use crate::chrome::snapshot::ClientShellLayout;
use crate::chrome::tabs::MIN_TAB_STRIP_WIDTH;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
};

const LABEL: &str = " Fit ";
const WIDTH: u16 = LABEL.len() as u16;

impl App {
    pub(super) fn can_fit_pane(&self, id: &str) -> bool {
        !self.shell.auto_claim_size
            && self.pane.target() == Some(id)
            && self.pane.has_fresh_paint()
            && !self.pane.has_vt_error()
            && self.pane.has_size_mismatch()
    }

    fn fit_size_badge_text(&self) -> Option<String> {
        let (cols, rows) = self.pane.program_grid()?;
        Some(
            match self.pane.horizontal_pan_offset().filter(|&pan| pan > 0) {
                Some(pan) => format!(" {cols}×{rows} +{pan} "),
                None => format!(" {cols}×{rows} "),
            },
        )
    }

    /// Reserve space only in existing chrome. The original layout still
    /// drives pane sizes and overlays. A hidden tab bar stays hidden.
    pub(super) fn reserve_fit_action(
        &mut self,
        mut layout: ClientShellLayout,
    ) -> ClientShellLayout {
        self.take_control_hit = Rect::default();
        self.size_badge_rect = Rect::default();
        if !self
            .focused
            .as_deref()
            .is_some_and(|id| self.can_fit_pane(id))
            || self.mode != Mode::Normal
            || self.popup.is_some()
            || self.peek.is_some()
        {
            return layout;
        }

        if !layout.tab_bar.is_empty() && layout.tab_bar.width >= WIDTH + MIN_TAB_STRIP_WIDTH {
            let bar = &mut layout.tab_bar;
            bar.width -= WIDTH;
            self.take_control_hit = Rect::new(bar.right(), bar.y, WIDTH, 1);
            if let Some(badge) = self.fit_size_badge_text() {
                let badge_w = badge.chars().count() as u16;
                if bar.width >= badge_w + MIN_TAB_STRIP_WIDTH + 4 {
                    bar.width -= badge_w;
                    self.size_badge_rect = Rect::new(bar.right(), bar.y, badge_w, 1);
                }
            }
        } else if !layout.mobile_header.is_empty()
            && layout.mobile_header.width >= WIDTH + MOBILE_BUTTON_WIDTH + 1 + MOBILE_STATUS_MIN
        {
            let bar = &mut layout.mobile_header;
            // Keep the mobile workspace switcher on the right edge.
            self.take_control_hit = Rect::new(bar.x, bar.y, WIDTH, 1);
            bar.x += WIDTH;
            bar.width -= WIDTH;
        }
        layout
    }

    pub(super) fn draw_fit_action(&self, buf: &mut Buffer) {
        let p = &self.shell.palette;
        if !self.size_badge_rect.is_empty()
            && let Some(badge) = self.fit_size_badge_text()
        {
            let style = Style::default().fg(p.subtext0).bg(p.surface0);
            buf.set_stringn(
                self.size_badge_rect.x,
                self.size_badge_rect.y,
                badge,
                self.size_badge_rect.width as usize,
                style,
            );
        }
        let area = self.take_control_hit;
        if !area.is_empty() {
            let style = Style::default()
                .fg(p.accent)
                .bg(p.surface1)
                .add_modifier(Modifier::BOLD);
            buf.set_string(area.x, area.y, LABEL, style);
        }
    }
}
