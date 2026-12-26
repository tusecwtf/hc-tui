// Derived from herdr src/app/popup.rs and src/client/shell/graphics.rs
// (Apache-2.0).
//! Drawing for the peek overlay and floating popup terminal.

use super::*;
use crate::popup_size::resolve_popup_geometry;
use ratatui::layout::Rect;

impl App {
    /// Draw the peek overlay, then the popup over it. The popup owns the
    /// host cursor while open; a peek never gets one (observe-only).
    pub(in crate::app) fn draw_popups(
        &mut self,
        buf: &mut ratatui::buffer::Buffer,
        now: Instant,
        occlusion: &mut crate::kitty_graphics::Occlusion,
    ) {
        use crate::chrome::popup_frame::{
            PopupChrome, PopupGeometry, dim_backdrop, dim_backdrop_in, overlay_bg, paint_frame,
            paint_frame_clipped,
        };
        use ratatui::style::{Modifier, Style};
        use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
        self.hit_map.popup = None;
        if self.popup.is_none() && self.peek.is_none() {
            return;
        }
        // The source composes overlays by rebuilding the wire frame as
        // ratatui cells (wire.rs u16_to_modifier drops extended underline
        // bits).
        for cell in &mut buf.content {
            cell.modifier = Modifier::from_bits_truncate(cell.modifier.bits() & !0xf000);
        }
        let backdrop = self.shell.popup_backdrop;
        let shadow = self.shell.popup_shadow;
        let mut dimmed_full = false;
        if let Some(g) = self.peek_geometry() {
            dim_backdrop(buf, &self.shell.palette, backdrop, None);
            dimmed_full = true;
            crate::chrome::popup_frame::cover_popup(occlusion, g.outer, buf.area, &self.shell);
            let title = self
                .peek
                .as_ref()
                .and_then(|peek| {
                    self.view
                        .inventory
                        .get(&peek.terminal)
                        .and_then(|t| t.labels.get("herdr.title").cloned())
                        .filter(|t| !t.is_empty())
                        .or_else(|| Some(peek.terminal.clone()))
                })
                .unwrap_or_default();
            if let Some(peek) = self.peek.as_mut() {
                let palette = &self.shell.palette;
                let frame_geom = PopupGeometry {
                    outer: g.outer,
                    border: g.frame,
                    inner: g.inner,
                };
                paint_frame(
                    buf,
                    frame_geom,
                    palette.accent,
                    PopupChrome::Terminal,
                    palette,
                    shadow,
                );
                let ov_bg = overlay_bg(palette);
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(palette.accent).bg(ov_bg))
                    .style(Style::default().bg(ov_bg))
                    .title(format!(
                        " peek {title} — enter keeps it as a tab, esc closes "
                    ));
                let inner = block.inner(g.frame);
                block.render(g.frame, buf);
                let header = Rect::new(inner.x, inner.y, inner.width, 1);
                let surface = Rect::new(
                    inner.x,
                    inner.y + 1,
                    inner.width,
                    inner.height.saturating_sub(1),
                );
                Paragraph::new(format!(" {}", title))
                    .style(
                        Style::default()
                            .fg(palette.text)
                            .bg(ov_bg)
                            .add_modifier(Modifier::BOLD),
                    )
                    .render(header, buf);
                crate::chrome::wide::clear_overlay(buf, surface);
                crate::app::draw::draw_terminal(&mut peek.pane, surface, buf, now, true);
                // The peek surface is composed into the rebuilt ratatui
                // frame: its extended underline bits drop too.
                for cell in &mut buf.content {
                    cell.modifier = Modifier::from_bits_truncate(cell.modifier.bits() & !0xf000);
                }
            }
        }
        let persistent = self.popup.as_ref().is_some_and(|p| p.persistent);
        let frame_area = self.frame_area();
        let geometry_area = self.popup_geometry_area(persistent);
        let Some(geometry) = self.popup.as_ref().and_then(|p| {
            let (width, height) = popup_dimensions(&self.live, p);
            resolve_popup_geometry(width, height, geometry_area)
        }) else {
            return;
        };
        if !dimmed_full {
            if persistent {
                dim_backdrop_in(buf, frame_area, &self.shell.palette, backdrop, None);
            } else {
                dim_backdrop(buf, &self.shell.palette, backdrop, None);
            }
        }
        // Derived from herdr src/client/shell/graphics.rs (Apache-2.0).
        // Match `Visibility::Popup`: start a content scope so the popup's own
        // Kitty graphics ignore earlier covers (while later overlays still crop
        // them) and replace main-pane placements with the popup's placements.
        crate::chrome::popup_frame::cover_popup_start(
            occlusion,
            geometry.outer,
            geometry_area,
            &self.shell,
        );
        let border_fg = self.float_border_color(persistent);
        let frame_geom = PopupGeometry {
            outer: geometry.outer,
            border: geometry.frame,
            inner: geometry.inner,
        };
        paint_frame_clipped(
            buf,
            frame_geom,
            geometry_area,
            border_fg,
            PopupChrome::Terminal,
            &self.shell.palette,
            shadow,
        );
        let ov_bg = overlay_bg(&self.shell.palette);
        let block = if persistent {
            self.float_block(geometry.frame)
        } else {
            let title = self
                .popup
                .as_ref()
                .and_then(|p| self.view.inventory.get(&p.terminal))
                .and_then(|t| t.labels.get("herdr.title").cloned())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "popup".to_owned());
            let title = self.popup_border_title(title);
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(border_fg).bg(ov_bg))
                .style(Style::default().bg(ov_bg))
                .title(title)
        };
        let show_images = self.host_graphics_enabled();
        let Some(popup) = self.popup.as_mut() else {
            return;
        };
        popup.pane.set_kitty_graphics(show_images);
        let inner = block.inner(geometry.frame);
        block.render(geometry.frame, buf);
        // The attach's cells are `terminal_cols` wide — one column
        // narrower than `inner` when the popup is wide, like the
        // reference's `terminal_width` asymmetry.
        let surface = Rect::new(
            inner.x,
            inner.y,
            inner.width.min(geometry.terminal_cols),
            inner.height.min(geometry.terminal_rows),
        );
        // The block fills the interior with `overlay_bg`; reset
        // the terminal surface area so VT cells keep their default
        // background transparency (`blit_pane_surface` only paints terminal cells).
        crate::chrome::wide::clear_overlay(buf, surface);
        let wish = crate::app::draw::draw_terminal(&mut popup.pane, surface, buf, now, false);
        // The popup's VT cells went through the same ratatui rebuild in
        // the reference — extended underline bits collapse to single.
        for cell in &mut buf.content {
            cell.modifier = Modifier::from_bits_truncate(cell.modifier.bits() & !0xf000);
        }
        let popup_terminal = popup.terminal.clone();
        let scroll = popup.pane.vt_ref().and_then(vt_scroll_metrics);
        let popup_graphics = if show_images {
            let mut wanted = Vec::new();
            if let Some(vt) = popup.pane.vt_ref() {
                crate::kitty_graphics::collect(
                    &mut wanted,
                    &popup_terminal,
                    surface,
                    vt,
                    popup.pane.cached_virtual_placeholders(),
                    (0, 0),
                );
            }
            for item in &mut wanted {
                item.overlay_content = true;
            }
            Some(wanted)
        } else {
            None
        };
        self.hit_map.popup = Some(crate::chrome::render::PaneHit {
            origin: (0, 0),
            rect: geometry.outer,
            inner_rect: if persistent { surface } else { inner },
            scrollbar_rect: None,
            scroll,
            pane_id: popup_terminal.clone(),
        });
        if let Some(wanted) = popup_graphics
            && !wanted.is_empty()
        {
            self.graphics_frame.extend(wanted);
        }
        if persistent {
            crate::chrome::selection_highlight::render_selection_highlight(
                self.selection.as_ref(),
                buf,
                &popup_terminal,
                surface,
                scroll,
                &self.shell.palette,
                &self.host_facts.theme,
            );
        } else {
            self.render_popup_selection(buf, inner);
        }
        self.draw_worker_titlebar(buf, geometry.frame);
        // The returned wish is surface-relative; shift into frame cells.
        self.want_cursor = crate::app::draw::CursorWish {
            pos: wish.pos.map(|(x, y)| (surface.x + x, surface.y + y)),
            anchor: wish.anchor.map(|(x, y)| (surface.x + x, surface.y + y)),
            ..wish
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::popup_size::PopupSize;

    #[tokio::test]
    async fn popup_propagates_remote_core_and_emits_overlay_kitty_graphics() {
        let mut app = crate::app::tests::app();
        app.remote_core_target = Some("host-a".into());
        app.area = (80, 24);
        app.shell.kitty_graphics = true;
        app.host_kitty_graphics = Some(true);
        let mut pane = app.new_pane();
        let mut vt = hc_vt::Vt::new(40, 12, 0);
        vt.enable_kitty_graphics().unwrap();
        // 1x1 RGB pixel (base64 "/wAA" = [0xff, 0x00, 0x00]).
        vt.feed(b"\x1b_Ga=T,f=24,s=1,v=1,i=7,c=2,r=2;/wAA\x1b\\");
        pane.install_test_vt(vt);
        app.popup = Some(PopupState {
            pane,
            terminal: "t-pop".into(),
            width: Some(PopupSize::Cells(40)),
            height: Some(PopupSize::Cells(12)),
            owner_tab: None,
            persistent: false,
            key: None,
            created_ms: 1,
            seen: true,
            worker: None,
        });
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 80, 24));
        let mut occlusion = crate::kitty_graphics::Occlusion::default();
        app.draw_popups(&mut buf, Instant::now(), &mut occlusion);
        assert!(app.popup.as_ref().unwrap().pane.kitty_graphics_enabled());
        assert_eq!(app.graphics_frame.len(), 1);
        assert!(app.graphics_frame[0].overlay_content);
        assert_eq!(app.graphics_frame[0].pane, "t-pop");
        let popup_inner = app.hit_map.popup.as_ref().unwrap().inner_rect;
        assert_eq!(app.graphics_frame[0].area.x, popup_inner.x);
        assert_eq!(app.graphics_frame[0].area.y, popup_inner.y);
        let mut encoded = Vec::new();
        let mut graphics = std::mem::take(&mut app.graphics);
        let wanted = std::mem::take(&mut app.graphics_frame);
        graphics.encode_into(&mut encoded, &wanted, &occlusion, |want, visit| {
            if let Some(vt) = app.displayed_pane(&want.pane).and_then(|p| p.vt_ref()) {
                vt.with_kitty_image_bytes(want.image.id, |info, bytes| {
                    if info == want.image {
                        visit(info, bytes);
                    }
                });
            }
        });
        assert!(
            !encoded.is_empty(),
            "popup image must ignore its own cover and emit kitty graphics"
        );
    }
}
