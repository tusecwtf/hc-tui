//! Frame composition: sidebar half, the pane's VT screen, a status
//! line and the help/selector overlays. One `layout` function owns the
//! pane geometry — the attach allocation and the renderer see the
//! exact same inner rect, so no row or column is silently clipped.
//!
//! Visible panes paint through their `PaneRenderCache` (R2-T4): a
//! clean VT replays its cached surface for zero cell reads while a
//! dirty one repaints only the rows the render state reports, so one
//! dirty pane among many costs its share of the frame's cell work.

use std::sync::atomic::Ordering;
use std::time::Instant;

use hc_vt::{CellColor, CursorShape, Rgb, Wide};
use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Paragraph, Widget};

use super::pane::Paint;
pub(crate) use super::pane_geometry::pane_inner;
use super::pane_geometry::{focused_tab_count, inner_for, pane_infos, split_borders};
use super::{App, Mode};

#[path = "draw_overlays.rs"]
mod draw_overlays;
#[path = "draw_terminal.rs"]
mod draw_terminal;
#[cfg(test)]
#[path = "draw_tests.rs"]
mod tests;

#[cfg(test)]
use draw_terminal::draw_terminal_counted;
pub(in crate::app) use draw_terminal::{draw_terminal, mark_wide_tail_slots};
use draw_terminal::{draw_terminal_region, mark_wide_tail_slots_skipping};

/// What the frame wants the outer cursor to look like: a real
/// position inside `inner` (suppressed for overlays/observe) and the
/// program's shape, which `run` applies to the backend on change.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CursorWish {
    /// Inner-rect-relative position, or none (hidden).
    pub pos: Option<(u16, u16)>,
    /// Explicit hidden cursor position, or None for Source fallback memory.
    pub anchor: Option<(u16, u16)>,
    /// The inner program's cursor shape.
    pub shape: CursorShape,
    /// Whether it blinks (`CSI 5 SP q` shows a blinking bar, not steady).
    pub blinking: bool,
}

/// One displayed frame into `frame`'s buffer.
///
/// The chrome (sidebar, tab bar, mobile header) is drawn by the ported
/// `render_shell`; the attached pane's VT grid fills `pane_surface`'s
/// inner rect under the reference pane-chrome rules; the mode bar
/// overlays the pane surface's last row outside Terminal mode.
pub fn draw(app: &mut App, frame: &mut ratatui::Frame, now: Instant) {
    let area = frame.area();
    let buf = frame.buffer_mut();
    // Source acknowledges a current visible surface during composition, so an
    // already viewed completion does not flash Done before its Idle frame.
    let visible = app.visible_panes();
    for id in &visible {
        if let Some(pane) = app.displayed_pane_mut(id) {
            pane.reconcile_checkpoint(now);
        }
    }
    let painted = visible
        .into_iter()
        .filter(|id| app.displayed_pane(id).is_some_and(|p| p.has_fresh_paint()))
        .collect::<Vec<_>>();
    // The open worker popup is a view of its worker: `displayed_pane` never
    // returns `popup.pane`, so it is acknowledged here.
    let painted = painted
        .into_iter()
        .chain(app.viewed_worker_popup())
        .collect::<Vec<_>>();
    for pane_id in painted {
        app.presentation.acknowledge(
            &mut app.projection,
            &pane_id,
            app.outer_focused,
            &app.waiting,
        );
    }
    app.sync_agent_status_clock(now);
    let collapsed = app.shell_state.sidebar_collapsed;
    let layout = app.shell.layout_config().layout(
        area.width,
        area.height,
        collapsed,
        focused_tab_count(app),
        app.sidebar_width,
    );
    let chrome_layout = app.reserve_fit_action(layout);
    let update_latest = app.update_ready_version().map(str::to_owned);
    let restart_ready = app.restart_ready.clone();
    let update_badge =
        crate::chrome::render::UpdateBadge::new(update_latest.as_deref(), restart_ready.as_deref());
    let (dragged_workspace_id, workspace_drop_indicator_row) = match &app.chrome_drag {
        Some(super::mouse::ChromeDrag::Workspace {
            source_workspace_id,
            target,
        }) => (
            Some(source_workspace_id.as_str()),
            target.as_ref().map(|(_, row)| *row),
        ),
        _ => (None, None),
    };
    let state = crate::chrome::render::ShellRenderState {
        machine_diagnostics: &app.shell_state.machine_diagnostics,
        endpoints: &app.projection.endpoints,
        active_endpoint_id: &app.projection.active_endpoint_id,
        collapsed_endpoints: &app.shell_state.collapsed_endpoints,
        collapsed_groups: &app.shell_state.collapsed_groups,
        remote_collapsed_groups: &app.shell_state.remote_collapsed_groups,
        agent_folds: crate::chrome::agent_folds::AgentFolds {
            local: &app.shell_state.collapsed_agent_spaces,
            remote: &app.shell_state.remote_collapsed_agent_spaces,
            expanded_helpers_local: &app.shell_state.expanded_agent_helpers,
            expanded_helpers_remote: &app.shell_state.remote_expanded_agent_helpers,
            idle_expanded: app.shell_state.agent_idle_group_expanded.unwrap_or(false),
            pinned_local: &app.shell_state.pinned_agents,
            pinned_remote: &app.shell_state.remote_pinned_agents,
            pinned_expanded: app.shell_state.agent_pinned_group_expanded.unwrap_or(true),
        },
        workspace_scroll: &mut app.shell_state.workspace_scroll,
        agent_scroll: &mut app.shell_state.agent_scroll,
        tab_scroll: &mut app.shell_state.tab_scroll,
        reveal_focused_workspace: &mut app.shell_state.reveal_focused_workspace,
        reveal_focused_tab: &mut app.shell_state.reveal_focused_tab,
        reveal_focused_agent: &mut app.shell_state.reveal_focused_agent,
        sidebar_collapsed: collapsed,
        sidebar_section_split: app.shell_state.sidebar_section_split,
        tab_drag_insert_index: app.tab_drag_index,
        selected_workspace_id: app.navigate_target.as_ref(),
        reveal_navigation_workspace: &mut app.shell_state.reveal_navigation_workspace,
        dragged_workspace_id,
        workspace_drop_indicator_row,
        update_badge,
        compact: app
            .shell_state
            .agent_status_clock
            .compact_context(app.shell.compact_sidebar, now),
    };
    app.hit_map = crate::chrome::render::render_shell(
        buf,
        chrome_layout,
        &app.projection.snapshot,
        &app.shell,
        state,
    );

    app.draw_fit_action(buf);
    let pane_infos = pane_infos(app, layout.pane_surface);
    // Resolved before the cache borrow: the border/title lookups read
    // `app` while `border_cache` mutably borrows `shell_state`.
    let pane_splits = split_borders(app, layout.pane_surface);
    let border_titles = pane_infos
        .iter()
        .map(|info| super::pane_geometry::border_label(app, &info.id))
        .collect::<Vec<_>>();
    crate::chrome::panes_draw::render_pane_borders_cached(
        &mut app.shell_state.border_cache,
        buf,
        app.shell.pane_borders,
        app.shell.pane_gaps,
        &pane_infos,
        &pane_splits,
        &|id| {
            pane_infos
                .iter()
                .position(|info| info.id == id)
                .and_then(|index| border_titles[index].clone())
        },
        &app.shell.palette,
    );
    if app.shell.mouse_capture
        && let Some(tab) = app.projection.snapshot.focused_tab_id.as_ref()
        && let Some(root) = app
            .projection
            .layouts
            .get(tab)
            .filter(|t| t.zoomed.is_none())
            .and_then(|t| t.root.as_ref())
    {
        let frames = pane_infos.iter().map(|p| p.rect).collect::<Vec<_>>();
        app.hit_map.pane_splits = root
            .layout(app.focused.as_deref())
            .0
            .splits(layout.pane_surface)
            .into_iter()
            .filter_map(|split| {
                let rect = super::layout_mouse::split_hit_rect(
                    &split,
                    app.shell.pane_borders.draws_borders(),
                    app.shell.pane_gaps,
                    &frames,
                )?;
                Some(super::layout_mouse::SplitHit {
                    rect,
                    split,
                    root: root.clone(),
                    tab: tab.clone(),
                })
            })
            .collect();
    }
    let inner = pane_inner(app, area.width, area.height);
    let mut cursor = CursorWish {
        pos: None,
        anchor: None,
        shape: CursorShape::Default,
        blinking: true,
    };
    let hide_cursor = app.help
        || app.file_preview.is_some()
        || app.dialog.is_some()
        || app.worktree.is_some()
        || app.menu.is_some()
        || app.global_menu.is_some()
        || app.machines.is_some()
        || app.navigator.is_some()
        || app.settings.is_some()
        || app.mode == Mode::Copy
        || (app.mode == Mode::Navigate && app.area.0 <= app.shell.mobile_width_threshold);
    let scrollbars = app.shell.pane_scrollbars;
    // The reference rebuilds the whole frame as ratatui cells whenever a
    // selection/search highlight or the copy-mode cursor paints
    // (wire.rs u16_to_modifier drops the extended underline bits), so the
    // styled underlines of every already-painted pane cell collapse to
    // single. Track whether this frame hits any of those paths.
    let mut pane_overlay_flatten = app
        .selection
        .as_ref()
        .is_some_and(|selection| selection.is_visible())
        || app
            .copy_mode
            .as_ref()
            .is_some_and(|copy_mode| !copy_mode.search_matches.is_empty());
    let probe = app.probe.clone();
    // Cache-blitted pane surfaces — their wide-tail slots arrive
    // pre-marked, so the final marking pass can skip their interiors.
    let mut cached_rects = Vec::with_capacity(pane_infos.len());
    let mut frame_links = crate::hyperlinks::ScreenHyperlinks::default();
    let show_images = app.host_graphics_enabled();
    let mut graphics_frame = Vec::new();
    let mut occlusion = crate::kitty_graphics::Occlusion::default();
    for info in &pane_infos {
        let copy_column = app
            .copy_mode
            .as_ref()
            .filter(|copy| copy.pane_id == info.id)
            .map(|copy| copy.cursor.col);
        let Some((content, track, viewport)) = app.displayed_pane_mut(&info.id).map(|pane| {
            let tile = crate::chrome::panes::pane_inner_rect(info.rect, info.borders);
            pane.sync_viewport_pin(tile.height);
            let (inner, track, mut view) = inner_for(pane, info, scrollbars);
            view.origin.0 = pane.first_column(inner.width, copy_column);
            (inner, track, view)
        }) else {
            continue;
        };
        let scroll = viewport.scroll;
        let hit = crate::chrome::render::PaneHit {
            origin: viewport.origin,
            rect: info.rect,
            inner_rect: content,
            scrollbar_rect: track,
            scroll,
            pane_id: info.id.clone(),
        };
        // The reference's `apply_pane_surface`: the frame's metrics sync
        // the copy snapshot before its highlights and cursor paint.
        app.sync_copy_surface(&info.id, content, scroll);
        let copy_coherent = super::copy_render::copy_surface_coherent(app.copy_mode.as_ref(), &hit);
        let suppressed = !info.is_focused || hide_cursor;
        let Some(pane) = app.displayed_pane_mut(&info.id) else {
            continue;
        };
        let ime_state = CjkImePaneState {
            sync_holding: pane.vt_ref().is_none_or(|vt| vt.mode(2026) == Ok(true)),
            native_scrolled_back: pane
                .vt_ref()
                .and_then(|vt| vt.scrollbar())
                .is_some_and(|bar| bar.offset + bar.len < bar.total),
        };
        let (wish, cells_read, used_cache) =
            draw_terminal_region(pane, content, buf, now, suppressed, hit.origin);
        probe.cells_painted.fetch_add(cells_read, Ordering::Relaxed);
        if show_images && let Some(vt) = pane.vt_ref() {
            crate::kitty_graphics::collect(
                &mut graphics_frame,
                &info.id,
                content,
                vt,
                pane.cached_virtual_placeholders(),
                hit.origin,
            );
        }
        if used_cache {
            pane.remember_window(viewport, wish);
            probe
                .cells_updated
                .fetch_add(pane.changed_surface_cells(), Ordering::Relaxed);
            for span in pane.cached_hyperlinks() {
                frame_links.insert_span(content, span);
            }
            cached_rects.push(content);
        }
        if let Some(hover) = app
            .link_hover
            .as_ref()
            .filter(|h| h.pane_id == info.id && !h.spans.is_empty())
        {
            for &(ry, c0, c1) in &hover.spans {
                let Some(row) = ry
                    .checked_sub(hit.origin.1)
                    .filter(|&row| row < content.height)
                else {
                    continue;
                };
                let Some(end) = c1.checked_sub(hit.origin.0) else {
                    continue;
                };
                let y = content.y + row;
                let end = end.min(content.width.saturating_sub(1));
                for cx in c0.saturating_sub(hit.origin.0)..=end {
                    let x = content.x + cx;
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.modifier |= Modifier::UNDERLINED;
                    }
                }
            }
        }
        // The reference paints non-current matches over the already
        // composed pane surface, then the selection, then the current
        // match and the copy cursor.
        if copy_coherent {
            super::copy_render::render_copy_search_highlights(
                buf,
                app.copy_mode.as_ref(),
                &hit,
                &app.shell.palette,
                false,
                &mut occlusion,
            );
        }
        let stale_copy_projection = !copy_coherent
            && app
                .copy_mode
                .as_ref()
                .is_some_and(|copy_mode| copy_mode.pane_id == info.id)
            && app
                .selection
                .as_ref()
                .is_some_and(|selection| selection.pane_id == info.id);
        if !stale_copy_projection
            && let Some(selection) = app
                .selection
                .as_ref()
                .filter(|selection| selection.is_visible() && selection.pane_id == info.id)
        {
            let style = crate::chrome::selection_highlight::selection_style(
                &app.shell.palette,
                &app.host_facts.theme,
            );
            for rect in selection.visible_rects(content, scroll, hit.origin.0) {
                occlusion.cover(rect);
                buf.set_style(rect, style);
            }
        }
        if copy_coherent {
            super::copy_render::render_copy_search_highlights(
                buf,
                app.copy_mode.as_ref(),
                &hit,
                &app.shell.palette,
                true,
                &mut occlusion,
            );
            if app.mode == Mode::Copy
                && let Some(copy_mode) = app.copy_mode.as_ref()
            {
                pane_overlay_flatten |= super::copy_render::render_copy_cursor(
                    buf,
                    copy_mode,
                    &hit,
                    &app.shell.palette,
                    &mut occlusion,
                );
            }
        }
        if info.is_focused {
            cursor =
                apply_cjk_ime_cursor(app, &info.id, ime_state, content, scroll, suppressed, wish);
        }
        if !info.id.is_empty() {
            app.hit_map.panes.push(hit);
        }
        crate::chrome::panes_draw::render_pane_scrollbar(
            buf,
            scroll,
            track,
            &app.shell.palette,
            info.is_focused,
        );
    }
    // A retained VT keeps its picture while its machine is away; the
    // placeholder or file preview modal draws over it, so the host must show none.
    app.graphics_frame =
        if super::notices::machine_placeholder_shows(app) || app.file_preview.is_some() {
            Vec::new()
        } else {
            graphics_frame
        };
    let link_cells_before: Vec<(u16, u16, ratatui::buffer::Cell)> = if frame_links.is_empty() {
        Vec::new()
    } else {
        frame_links
            .coords()
            .filter_map(|(x, y)| buf.cell((x, y)).map(|c| (x, y, c.clone())))
            .collect()
    };
    super::notices::active_machine_placeholder(app, buf, layout.pane_surface);
    let (mode_bar, overlay_painted) = draw_overlays::render_overlays_and_cursor(
        app,
        buf,
        area,
        &layout,
        inner,
        now,
        cursor,
        pane_overlay_flatten,
        &mut occlusion,
    );
    app.graphics_occlusion = occlusion;
    if app.file_preview.is_some() {
        app.graphics_frame = app.preview_graphics_wanted();
    }
    let mobile_switcher = !layout.mobile_header.is_empty()
        && app.mode == Mode::Navigate
        && !app.mobile_switcher_suspended;
    let fullscreen_modal = app.help
        || app.file_preview.is_some()
        || app.dialog.is_some()
        || app.worktree.is_some()
        || app.navigator.is_some()
        || app.settings.is_some()
        || app.update_modal.is_some()
        || app.machines.is_some()
        || mobile_switcher
        || super::notices::machine_placeholder_shows(app);
    if fullscreen_modal {
        frame_links.clear();
    } else {
        if overlay_painted || mode_bar.is_some() {
            for (x, y, before) in &link_cells_before {
                if let Some(after) = buf.cell((*x, *y))
                    && (after.symbol() != before.symbol()
                        || after.fg != before.fg
                        || after.bg != before.bg)
                {
                    frame_links.remove_cell(*x, *y);
                }
            }
        }
        if let Some(bar) = mode_bar {
            frame_links.clear_rect(bar);
        }
        if let Some(hit) = app.hit_map.popup.as_ref()
            && app.menu.is_none()
            && app.global_menu.is_none()
            && let Some(popup) = app.popup.as_ref()
        {
            frame_links.clear_rect(hit.rect);
            for span in popup.pane.cached_hyperlinks() {
                frame_links.insert_span(hit.inner_rect, span);
            }
        }
    }
    app.frame_hyperlinks = frame_links;
    // Any overlay composited over a pane surface may have written over a
    // wide-tail slot — a full rescan is required. Without overlays the
    // cache-blitted interiors are already marked and the walk skips them.
    if overlay_painted {
        mark_wide_tail_slots(buf);
    } else {
        mark_wide_tail_slots_skipping(buf, &cached_rects, mode_bar);
    }
}

/// Bits 12-15 of the ratatui `Modifier` carry the underline kind — the
/// reference `UNDERLINE_STYLE_MASK`/`SHIFT` in protocol/wire.rs.
const UNDERLINE_STYLE_SHIFT: u16 = 12;

// Derived from herdr src/ui/tab_surface.rs (Apache-2.0).
fn focused_pane_agent(app: &App, pane_id: &str) -> Option<crate::config::agent::Agent> {
    app.agent_record_of(pane_id)
        .and_then(|agent| agent.agent.as_deref())
        .and_then(crate::config::agent::parse_agent_label)
        .or_else(|| {
            let term = app.view.inventory.get(pane_id)?;
            crate::project::effective_status(term)
                .map(|status| status.app.as_str())
                .and_then(crate::config::agent::parse_agent_label)
                .or_else(|| {
                    term.foreground
                        .as_ref()
                        .map(|fg| fg.name.as_str())
                        .and_then(crate::config::agent::parse_agent_label)
                })
        })
}

// Derived from herdr src/ui/tab_surface.rs (Apache-2.0).
fn cjk_ime_reveal_applies(app: &App, pane_id: &str) -> bool {
    if !app.shell.reveal_hidden_cursor_for_cjk_ime {
        return false;
    }
    if !app.shell.cjk_ime_agent_filter_configured {
        return true;
    }
    focused_pane_agent(app, pane_id).is_some_and(|agent| app.shell.cjk_ime_agents.contains(&agent))
}

struct CjkImePaneState {
    sync_holding: bool,
    native_scrolled_back: bool,
}

// Derived from herdr src/ui/tab_surface.rs (Apache-2.0).
fn apply_cjk_ime_cursor(
    app: &App,
    pane_id: &str,
    state: CjkImePaneState,
    content: Rect,
    scroll: Option<crate::chrome::scroll::ScrollMetrics>,
    suppressed: bool,
    mut wish: CursorWish,
) -> CursorWish {
    if suppressed
        || content.is_empty()
        || state.sync_holding
        || !cjk_ime_reveal_applies(app, pane_id)
    {
        return wish;
    }
    let fits = |&(x, y): &(u16, u16)| x < content.width && y < content.height;
    let in_window_cursor = wish.pos.filter(fits).or(wish.anchor.filter(fits));
    // Under hc-tui's independent viewports (`auto_claim_size = false`), a
    // shorter viewer parked on the live cursor of a taller program grid also
    // reports `offset_from_bottom > 0`. Only treat it as scrolled back when
    // native history scrollback is active or the live cursor is out of view.
    let scrolled_back = state.native_scrolled_back
        || (scroll.is_some_and(|metrics| metrics.offset_from_bottom > 0)
            && in_window_cursor.is_none());
    if scrolled_back {
        wish.pos = None;
        return wish;
    }
    let pos = in_window_cursor.unwrap_or((0, 0));
    let (shape, blinking) = app.shell.cjk_ime_cursor_shape;
    CursorWish {
        pos: Some(pos),
        anchor: Some(pos),
        shape,
        blinking,
    }
}

#[path = "draw_style.rs"]
mod draw_style;
use draw_style::*;

#[cfg(test)]
mod cjk_ime_tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn render_pane_with(
        toml_src: &str,
        vt_bytes: &[u8],
        app_label: Option<&str>,
        scrolled_up: bool,
    ) -> crate::ansi::HostCursor {
        let dir = crate::test_support::TestDir::new("hctui-cjk-ime");
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, toml_src).unwrap();
        let loaded = crate::config::load(&cfg);
        let mut app = crate::app::tests::app();
        app.shell = crate::chrome::ClientShellConfig::from_config(&loaded.config, None, None, cfg);
        app.shell.draw_host_cursor = false;
        let mut term_rec = crate::sidebar::fixture::term("t1");
        term_rec.pid = Some(1);
        term_rec.created_ms = 1;
        term_rec
            .labels
            .insert("herdr.space".into(), "space-a".into());
        term_rec.labels.insert("herdr.tab".into(), "tab-a".into());
        if let Some(label) = app_label {
            term_rec.status = Some(hc_proto::terminal::Status {
                state: "working".into(),
                app: label.into(),
                ..Default::default()
            });
        }
        let mut view = hc_proto::watch::View {
            link: hc_proto::watch::Link::Online,
            rpc: hc_proto::watch::Link::Online,
            core: Some(hc_proto::hello::CoreInfo {
                id: "id-host-a".into(),
                name: "host-a".into(),
                hostname: None,
            }),
            machines: Some(vec![]),
            ..Default::default()
        };
        view.inventory_mut().replace(1, vec![term_rec]);
        app.view = view;
        app.focused = Some("t1".into());
        app.refresh_projection();
        let mut vt = hc_vt::Vt::new(53, 23, 100_000);
        vt.feed(vt_bytes);
        if scrolled_up {
            vt.scroll_to_row(0);
        }
        let mut pane = app.new_pane();
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        app.sched.mark_dirty(Instant::now());
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        app.maybe_draw(&mut term, Instant::now()).unwrap();
        app.resolve_host_cursor()
    }

    #[tokio::test]
    async fn hidden_cursor_stays_hidden_by_default() {
        let cursor = render_pane_with("", b"hi\x1b[?25l", None, false);
        assert!(!cursor.visible);
    }

    #[tokio::test]
    async fn enabled_with_empty_agents_reveals_hidden_cursor_in_configured_shape() {
        let cursor = render_pane_with(
            "[experimental]\nreveal_hidden_cursor_for_cjk_ime = true\ncjk_ime_cursor_shape = \"steady_bar\"\n",
            b"hi\x1b[?25l",
            None,
            false,
        );
        assert!(cursor.visible);
        assert_eq!(cursor.shape, 6);
        let blinking = render_pane_with(
            "[experimental]\nreveal_hidden_cursor_for_cjk_ime = true\ncjk_ime_cursor_shape = \"block\"\n",
            b"hi\x1b[?25l",
            None,
            false,
        );
        assert!(blinking.visible);
        assert_eq!(blinking.shape, 1);
    }

    #[tokio::test]
    async fn agent_allowlist_filters_non_matching_agents_and_unknown_only_lists() {
        let cfg = "[experimental]\nreveal_hidden_cursor_for_cjk_ime = true\ncjk_ime_agents = [\"claude\"]\ncjk_ime_cursor_shape = \"steady_underline\"\n";
        let matching = render_pane_with(cfg, b"hi\x1b[?25l", Some("claude"), false);
        assert!(matching.visible);
        assert_eq!(matching.shape, 4);

        let non_matching = render_pane_with(cfg, b"hi\x1b[?25l", Some("codex"), false);
        assert!(!non_matching.visible);

        let unknown = render_pane_with(
            "[experimental]\nreveal_hidden_cursor_for_cjk_ime = true\ncjk_ime_agents = [\"nonexistent\"]\n",
            b"hi\x1b[?25l",
            Some("claude"),
            false,
        );
        assert!(!unknown.visible);
    }

    #[tokio::test]
    async fn scrolled_back_pane_suppresses_cjk_ime_cursor_reveal() {
        let mut bytes = Vec::new();
        for i in 0..40 {
            bytes.extend_from_slice(format!("line {i}\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"\x1b[?25l");
        let cursor = render_pane_with(
            "[experimental]\nreveal_hidden_cursor_for_cjk_ime = true\n",
            &bytes,
            None,
            true,
        );
        assert!(!cursor.visible);
    }

    #[tokio::test]
    async fn disabled_preserves_live_cursor_on_shorter_viewport_over_taller_grid() {
        let mut app = crate::app::tests::app();
        app.shell.reveal_hidden_cursor_for_cjk_ime = false;
        let wish = CursorWish {
            pos: Some((3, 1)),
            anchor: Some((3, 1)),
            shape: CursorShape::Bar,
            blinking: true,
        };
        let scroll = Some(crate::chrome::scroll::ScrollMetrics {
            offset_from_bottom: 19,
            max_offset_from_bottom: 19,
            viewport_rows: 23,
        });
        let state = CjkImePaneState {
            sync_holding: false,
            native_scrolled_back: false,
        };
        let out = apply_cjk_ime_cursor(
            &app,
            "t1",
            state,
            Rect::new(0, 0, 53, 23),
            scroll,
            false,
            wish,
        );
        assert_eq!(out.pos, Some((3, 1)));
        assert_eq!(out.anchor, Some((3, 1)));
        assert_eq!(out.shape, CursorShape::Bar);
        assert!(out.blinking);

        // When enabled, a live hidden cursor still inside a taller grid's
        // viewport reveals, while an out-of-window cursor suppresses.
        app.shell.reveal_hidden_cursor_for_cjk_ime = true;
        app.shell.cjk_ime_cursor_shape = (CursorShape::Block, false);
        let hidden_in_view = CursorWish {
            pos: None,
            anchor: Some((3, 1)),
            shape: CursorShape::Default,
            blinking: true,
        };
        let revealed = apply_cjk_ime_cursor(
            &app,
            "t1",
            CjkImePaneState {
                sync_holding: false,
                native_scrolled_back: false,
            },
            Rect::new(0, 0, 53, 23),
            scroll,
            false,
            hidden_in_view,
        );
        assert_eq!(revealed.pos, Some((3, 1)));
        assert_eq!(revealed.shape, CursorShape::Block);
        assert!(!revealed.blinking);

        let hidden_out_of_view = CursorWish {
            pos: None,
            anchor: None,
            shape: CursorShape::Default,
            blinking: true,
        };
        let suppressed = apply_cjk_ime_cursor(
            &app,
            "t1",
            CjkImePaneState {
                sync_holding: false,
                native_scrolled_back: false,
            },
            Rect::new(0, 0, 53, 23),
            scroll,
            false,
            hidden_out_of_view,
        );
        assert_eq!(suppressed.pos, None);
    }

    #[tokio::test]
    async fn reload_toggles_cjk_ime_reveal_live_on_cached_frame() {
        let dir = crate::test_support::TestDir::new("hctui-cjk-ime-reload-live");
        let cfg = dir.join("config.toml");
        std::fs::write(&cfg, "").unwrap();
        let mut app = crate::app::tests::app();
        app.shell.local_config_path = cfg.clone();
        app.shell.draw_host_cursor = false;
        let mut term_rec = crate::sidebar::fixture::term("t1");
        term_rec.pid = Some(1);
        term_rec.created_ms = 1;
        term_rec
            .labels
            .insert("herdr.space".into(), "space-a".into());
        term_rec.labels.insert("herdr.tab".into(), "tab-a".into());
        let mut view = hc_proto::watch::View {
            link: hc_proto::watch::Link::Online,
            rpc: hc_proto::watch::Link::Online,
            core: Some(hc_proto::hello::CoreInfo {
                id: "id-host-a".into(),
                name: "host-a".into(),
                hostname: None,
            }),
            machines: Some(vec![]),
            ..Default::default()
        };
        view.inventory_mut().replace(1, vec![term_rec]);
        app.view = view;
        app.focused = Some("t1".into());
        app.refresh_projection();
        let mut vt = hc_vt::Vt::new(53, 23, 100_000);
        vt.feed(b"hi\x1b[?25l");
        let mut pane = app.new_pane();
        pane.install_test_vt(vt);
        app.observers.insert("t1".into(), pane);
        let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let t0 = Instant::now();

        app.sched.mark_dirty(t0);
        app.maybe_draw(&mut term, t0).unwrap();
        assert!(!app.resolve_host_cursor().visible);

        std::fs::write(
            &cfg,
            "[experimental]\nreveal_hidden_cursor_for_cjk_ime = true\ncjk_ime_cursor_shape = \"steady_bar\"\n",
        )
        .unwrap();
        app.reload_config();
        app.shell.draw_host_cursor = false;
        let t1 = t0 + std::time::Duration::from_millis(50);
        app.sched.mark_dirty(t1);
        app.maybe_draw(&mut term, t1).unwrap();
        let revealed = app.resolve_host_cursor();
        assert!(revealed.visible);
        assert_eq!(revealed.shape, 6);

        std::fs::write(
            &cfg,
            "[experimental]\nreveal_hidden_cursor_for_cjk_ime = false\n",
        )
        .unwrap();
        app.reload_config();
        app.shell.draw_host_cursor = false;
        let t2 = t1 + std::time::Duration::from_millis(50);
        app.sched.mark_dirty(t2);
        app.maybe_draw(&mut term, t2).unwrap();
        assert!(!app.resolve_host_cursor().visible);
    }
}
