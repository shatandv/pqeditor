//! The data grid: header with sort controls, windowed rows, inline editing,
//! selection, context menus.
//!
//! Renders only visible rows (egui_extras `TableBuilder::body.rows`), reads
//! through the `RowCache`, applies the edit overlay. Missing pages are
//! requested from the engine after the draw pass.
//!
//! Header events are deferred: the header closure runs while the body
//! closure holds the mutable `FileState`, so header interactions record
//! `HeaderEvent`s and are applied after the table is drawn.

use egui::{Align, Color32, Key, Label, RichText, Sense, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};

use crate::app::{App, FileState, ScrollRequest};
use crate::data::engine::{Job, RowAnchor};
use crate::data::model::PAGE_SIZE;
use crate::data::types::{CellValue, ColType, SortKey};
use crate::theme;
use crate::util::fmt_count;

const HEADER_HEIGHT: f32 = 26.0;
const ROWNUM_WIDTH: f32 = 64.0;

/// Deferred row-number interactions (insert row above/below).
enum RowEvent {
    InsertAbove(u64),
    InsertBelow(u64),
}

/// Deferred header interactions.
enum HeaderEvent {
    Sort { col: usize, append: bool },
    SortDesc { col: usize },
    SortAdd { col: usize, ascending: bool },
    SortRemove { col: usize },
    Filter { col: usize },
    Stats { col: usize },
    CopyName { col: usize },
    SelectCol { col: usize },
    DropCol { col: usize },
}

pub fn draw(ui: &mut Ui, app: &mut App) {
    let App { engine, file, .. } = app;
    let Some(file) = file else { return };
    let engine = &*engine;

    let total = file.grid.cache.total() as usize;
    let ncols = file.grid.schema.len();

    // Deleted columns are hidden client-side; indices stay stable because
    // save uses EXCLUDE instead of rewriting the schema in place.
    let visible_cols: Vec<usize> = (0..ncols)
        .filter(|c| !file.grid.overlay.is_col_deleted(*c))
        .collect();
    let ncols_visible = visible_cols.len();

    let schema = file.grid.schema.clone();
    let sort_state = file.grid.sort.clone();
    let filter_text = file.grid.filter.clone();
    let scroll_to = file.scroll_to_row.take();
    let sel_rect = file.selection.map(|s| s.rect(total as u64, ncols));
    let sel_head = file.selection.map(|s| s.head);

    let mut header_events: Vec<HeaderEvent> = Vec::new();
    let mut row_events: Vec<RowEvent> = Vec::new();
    // Horizontal geometry, recorded in the body pass (content space).
    const HX_INVALID: (f32, f32) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    file.hscroll_x.resize(ncols + 1, HX_INVALID);
    // Programmatic horizontal offset override (arrow-key edge scroll and
    // drag past the edge): applied through the outer scroll area's
    // horizontal_scroll_offset this frame only, so it never fights the
    // user's own scrolling.
    let mut offset_override: Option<f32> = None;
    if let Some((col, right)) = file.scroll_to_col.take() {
        if let Some((x0, x1)) = col_content_range(file, &visible_cols, col) {
            let (view_offset, span) = file.hscroll_offset_span;
            // Excel: scroll just enough to reveal the new column.
            offset_override = edge_scroll_offset(x0, x1, view_offset, span, right);
        }
    } else if file.drag_select.is_some() {
        let (offset, span) = file.hscroll_offset_span;
        if span > 0.0
            && let Some(px) = ui.input(|i| i.pointer.latest_pos().map(|p| p.x))
        {
            let content_x = px - file.hscroll_screen_left + offset;
            if content_x > offset + span - 10.0 {
                offset_override = Some(offset + 40.0);
            } else if content_x < offset + 10.0 {
                offset_override = Some((offset - 40.0).max(0.0));
            }
        }
    }
    let mut vis_x = egui::Rangef::point(f32::NEG_INFINITY);
    let mut scroll_geo: Option<(f32, f32, f32)> = None;
    let mut outer_out: Option<egui::containers::scroll_area::ScrollAreaOutput<()>> = None;
    // Visible row range, filled during the body pass for page requests.
    let mut seen: Option<(usize, usize)> = None;

    // Column-separator x offsets, relative to the row-number cell's left
    // edge (StripLayout advances width + item spacing). Visual only: the
    // lines are painted in the row-number cell, which is unclipped, so
    // they run continuously down the body.
    let sep_offsets: Vec<f32> = {
        let sp = ui.spacing().item_spacing.x;
        let mut x = ROWNUM_WIDTH + sp * 0.5;
        let mut v = vec![x];
        for &col in visible_cols.iter() {
            x += file
                .grid
                .col_widths
                .get(col)
                .copied()
                .unwrap_or(crate::data::model::DEFAULT_COL_WIDTH)
                + sp;
            v.push(x);
        }
        v
    };
    let sep_offsets = &sep_offsets;

    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(theme::BG_WINDOW))
        .show(ui, |ui| {
            if total == 0 || ncols_visible == 0 {
                empty_state(ui, file);
                return;
            }

            // Column widths are ours (GridState::col_widths), resized from
            // the header row: egui_extras' own resize handles span only
            // the body rows (its `table_top` is captured below the
            // header), so header resize has to be implemented here.
            // The horizontal scroll area owns the x axis: the header is
            // part of its content so it co-scrolls with the body (the
            // header drawn on the panel itself would inflate the panel's
            // max_rect to the content width, which made the scroll area
            // believe nothing overflows).
            let mut hscroll_area = egui::ScrollArea::new([true, false])
                .id_salt("pq-hscroll")
                .auto_shrink([false, false])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                .animated(false);
            if let Some(o) = offset_override {
                hscroll_area = hscroll_area.horizontal_scroll_offset(o);
            }
            outer_out = Some(hscroll_area.show(ui, |ui| {
                let mut table = TableBuilder::new(ui)
                    .id_salt("pq-grid")
                    .striped(false)
                    .resizable(false)
                    .cell_layout(egui::Layout::left_to_right(Align::Center))
                    .column(Column::exact(ROWNUM_WIDTH))
                    .vscroll(true)
                    .animate_scrolling(false)
                    .auto_shrink([false, false]);
                for &col in visible_cols.iter() {
                    let w = file
                        .grid
                        .col_widths
                        .get(col)
                        .copied()
                        .unwrap_or(crate::data::model::DEFAULT_COL_WIDTH);
                    table = table.column(Column::exact(w).clip(true));
                }
                let table = match scroll_to {
                    Some(ScrollRequest::Center(idx)) => {
                        table.scroll_to_row(idx as usize, Some(Align::Center))
                    }
                    Some(ScrollRequest::Edge(idx, down)) => table.scroll_to_row(
                        idx as usize,
                        Some(if down { Align::Max } else { Align::Min }),
                    ),
                    None => table,
                };
                let _inner_scroll = table
                    .header(HEADER_HEIGHT, {
                        let events = &mut header_events;
                        let visible = &visible_cols;
                        let file = &mut *file;
                        move |mut header| {
                            header.col(|ui| {
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new("\u{25b2}#")
                                            .color(theme::TEXT_DIM)
                                            .size(11.0),
                                    );
                                });
                                // Separator between the row-number and first
                                // data column, continuous with the body lines.
                                let hr = ui.max_rect();
                                let hx = hr.right() + ui.spacing().item_spacing.x * 0.5;
                                ui.painter().line_segment(
                                    [egui::pos2(hx, hr.top()), egui::pos2(hx, hr.bottom())],
                                    ui.style().visuals.widgets.noninteractive.bg_stroke,
                                );
                            });
                            for &ci in visible.iter() {
                                let col = &schema[ci];
                                header.col(|ui| {
                                    draw_header_cell(
                                        ui,
                                        file,
                                        events,
                                        ci,
                                        &col.name,
                                        &sort_state,
                                        filter_text.as_ref(),
                                    );
                                });
                            }
                        }
                    })
                    .body(|mut body| {
                        // The viewport x-range in content coordinates (the
                        // body's own space), for next frame's edge scrolling.
                        vis_x = body.ui_mut().clip_rect().x_range();
                        body.rows(theme::ROW_HEIGHT, total, |mut row| {
                            let row_idx = row.index();
                            // View position: addresses the cache; the true file
                            // rowid comes from the fetched page.
                            let pos = row_idx as u64;
                            seen = Some(match seen {
                                Some((lo, hi)) => (lo.min(row_idx), hi.max(row_idx)),
                                None => (row_idx, row_idx),
                            });
                            // Row tint: any row inside the selection rect; the
                            // head cell gets its own frame (see draw_cell).
                            let row_selected =
                                sel_rect.is_some_and(|(r0, r1, _, _)| pos >= r0 && pos <= r1);
                            row.col(|ui| {
                                draw_rownum_cell(
                                    ui,
                                    file,
                                    &mut row_events,
                                    sep_offsets,
                                    pos,
                                    row_selected,
                                );
                            });
                            for &col in visible_cols.iter() {
                                row.col(|ui| {
                                    draw_cell(ui, file, pos, col, sel_rect, sel_head);
                                });
                            }
                        });
                    });
            }));
        });

    if let Some(out) = outer_out {
        scroll_geo = Some((
            out.state.clamped_offset().x,
            out.inner_rect.width(),
            out.inner_rect.left(),
        ));
    }
    if let Some((offset, span, screen_left)) = scroll_geo {
        file.hscroll_offset_span = (offset, span);
        file.hscroll_screen_left = screen_left;
        file.hscroll_view = (vis_x.min, vis_x.max);
    }

    // Track the rendered row range for Excel-style edge scrolling.
    file.visible_rows = seen.map(|(lo, hi)| (lo as u64, hi as u64));

    apply_row_events(file, engine, &mut row_events);

    // Deferred header actions (needs &mut file, which the closures released).
    let mut sorted = false;
    for event in header_events {
        match event {
            HeaderEvent::Sort { col, append } => {
                file.cycle_sort(col, append);
                sorted = true;
            }
            HeaderEvent::SortDesc { col } => {
                file.set_sort_desc(col);
                sorted = true;
            }
            HeaderEvent::SortAdd { col, ascending } => {
                file.add_sort(col, ascending);
                sorted = true;
            }
            HeaderEvent::SortRemove { col } => {
                file.remove_sort_key(col);
                sorted = true;
            }
            HeaderEvent::Filter { col } => {
                if file.grid.schema.get(col).is_some() {
                    let pop = crate::app::FilterPopover::new(col);
                    file.popover = Some(pop);
                    engine.send(Job::TopValues {
                        col,
                        limit: 200,
                        filter: file.grid.filter.clone(),
                    });
                }
            }
            HeaderEvent::Stats { col } => {
                if file.grid.schema.get(col).is_some() {
                    engine.send(Job::Stats {
                        col,
                        filter: file.grid.filter.clone(),
                    });
                }
            }
            HeaderEvent::CopyName { col } => {
                if let Some(c) = file.grid.schema.get(col) {
                    ui.ctx().copy_text(c.name.clone());
                }
            }
            HeaderEvent::SelectCol { col } => {
                let total = file.grid.cache.total();
                if total > 0 {
                    file.selection = Some(crate::app::Sel {
                        anchor: crate::app::Cell { pos: 0, col },
                        head: crate::app::Cell {
                            pos: total - 1,
                            col,
                        },
                    });
                }
            }
            HeaderEvent::DropCol { col } => file.drop_col(col),
        }
    }
    // A sort requery reset the cache total to 0; the grid would render "no
    // rows" until a count answers. FileState::cycle_sort does not send one
    // (it has no engine), so send it here.
    if sorted {
        let epoch = file.grid.cache.epoch();
        let filter = file.grid.filter.clone();
        engine.send(Job::Count { epoch, filter });
    }

    // Any pointer release ends a drag-select. A drag's release never lands
    // as `clicked()` on the release cell (press started elsewhere), so the
    // per-cell path cannot clear it.
    if ui.input(|i| i.pointer.any_released()) {
        file.pointer_release();
    }

    // Request pages the visible rows need (plus one page ahead).
    // missing_pages marks pages in-flight and dedups.
    if let Some((min_seen, max_seen)) = seen {
        let mut pages = file
            .grid
            .cache
            .missing_pages(min_seen as u64, (max_seen + 1) as u64);
        // Prefetch two pages ahead so fast scrolling rarely waits on the
        // worker (blank-row chunks while a page is in flight).
        let ahead = ((max_seen + 1) as u64) / PAGE_SIZE as u64;
        for next in [ahead, ahead + 1] {
            pages.extend(
                file.grid
                    .cache
                    .missing_pages(next * PAGE_SIZE as u64, next * PAGE_SIZE as u64 + 1),
            );
        }
        for page in pages {
            engine.send(Job::Rows {
                epoch: file.grid.cache.epoch(),
                page,
                sort: file.grid.sort.clone(),
                filter: file.grid.filter.clone(),
            });
        }
    }
}

fn draw_header_cell(
    ui: &mut Ui,
    file: &mut crate::app::FileState,
    events: &mut Vec<HeaderEvent>,
    col: usize,
    name: &str,
    sort: &[SortKey],
    filter: Option<&String>,
) {
    ui.spacing_mut().item_spacing.x = 4.0;
    let mut label = RichText::new(name).color(theme::TEXT_HEADER).size(12.5);
    let mut rank_label: Option<RichText> = None;
    if let Some(pos) = sort.iter().position(|k| k.col == col) {
        let key = sort[pos];
        let arrow = if key.ascending {
            "\u{25b2}"
        } else {
            "\u{25bc}"
        };
        label = RichText::new(format!("{name} {arrow}"))
            .color(theme::ACCENT_TEXT)
            .size(12.5);
        if sort.len() > 1 {
            ui.spacing_mut().item_spacing.x = 2.0;
            rank_label = Some(
                RichText::new((pos + 1).to_string())
                    .color(theme::ACCENT_TEXT)
                    .size(9.0)
                    .background_color(theme::ACCENT_SOFT),
            );
        }
    }
    // Non-selectable labels: selectable text would swallow the header's
    // clicks (same root cause as the dead cell clicks).
    ui.add(Label::new(label).selectable(false).sense(Sense::hover()));
    if let Some(rank) = rank_label {
        ui.add(Label::new(rank).selectable(false).sense(Sense::hover()));
    }
    if filter.is_some_and(|f| f.contains(name)) {
        ui.add(
            Label::new(RichText::new("\u{25be}").color(theme::ACCENT).size(10.0))
                .selectable(false)
                .sense(Sense::hover()),
        );
    }

    // Extend the hit area to the full header cell and track clicks.
    let resp = ui.interact(
        ui.max_rect(),
        ui.scope_id().with(("pq-hdr", col)),
        Sense::click(),
    );

    // Column separator in the header row (visual only, same stroke as the
    // body separators painted in draw_rownum_cell).
    let hr = ui.max_rect();
    let hx = hr.right() + ui.spacing().item_spacing.x * 0.5;
    ui.painter().line_segment(
        [egui::pos2(hx, hr.top()), egui::pos2(hx, hr.bottom())],
        ui.style().visuals.widgets.noninteractive.bg_stroke,
    );

    // Column resize from the HEADER only: a narrow drag strip at the
    // cell's right edge. Widths live in GridState::col_widths; the table
    // uses them as exact widths. (egui_extras' built-in resize handles
    // only cover the body rows, which is the opposite of what a user
    // expects — see the round-5 report.)
    let cell = ui.max_rect();
    let handle = egui::Rect::from_min_max(
        egui::pos2(cell.right() - 4.0, cell.top()),
        egui::pos2(cell.right() + 4.0, cell.bottom()),
    );
    let resize = ui.interact(
        handle,
        ui.scope_id().with(("pq-colw", col)),
        Sense::click_and_drag(),
    );
    let resize = resize.on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
    if resize.dragged()
        && let Some(p) = ui.ctx().pointer_latest_pos()
    {
        let w = (p.x - cell.left()).clamp(40.0, 2000.0);
        if let Some(slot) = file.grid.col_widths.get_mut(col) {
            *slot = w;
        }
    }
    if resp.clicked() {
        events.push(HeaderEvent::Sort {
            col,
            append: ui.input(|i| i.modifiers.shift),
        });
    }
    resp.context_menu(|ui| {
        if ui.button("sort ascending").clicked() {
            events.push(HeaderEvent::Sort { col, append: false });
            ui.close();
        }
        if ui.button("sort descending").clicked() {
            events.push(HeaderEvent::SortDesc { col });
            ui.close();
        }
        if ui.button("add to sort ascending").clicked() {
            events.push(HeaderEvent::SortAdd {
                col,
                ascending: true,
            });
            ui.close();
        }
        if ui.button("add to sort descending").clicked() {
            events.push(HeaderEvent::SortAdd {
                col,
                ascending: false,
            });
            ui.close();
        }
        if sort.iter().any(|k| k.col == col) && ui.button("remove from sort").clicked() {
            events.push(HeaderEvent::SortRemove { col });
            ui.close();
        }
        if ui.button("filter values\u{2026}").clicked() {
            events.push(HeaderEvent::Filter { col });
            ui.close();
        }
        if ui.button("column statistics").clicked() {
            events.push(HeaderEvent::Stats { col });
            ui.close();
        }
        if ui.button("select column").clicked() {
            events.push(HeaderEvent::SelectCol { col });
            ui.close();
        }
        if ui.button("drop column").clicked() {
            events.push(HeaderEvent::DropCol { col });
            ui.close();
        }
        if ui.button("copy column name").clicked() {
            events.push(HeaderEvent::CopyName { col });
            ui.close();
        }
    });
}

fn draw_rownum_cell(
    ui: &mut Ui,
    file: &mut FileState,
    events: &mut Vec<RowEvent>,
    sep_offsets: &[f32],
    pos: u64,
    selected: bool,
) {
    if selected {
        paint_row_bg(ui, theme::BG_SELECT);
    }
    // Column separators (visual only): one vertical line at every column
    // boundary. Painted here (this column is unclipped) with the painter
    // clip widened to the table width, so the lines run continuously down
    // the body. No interaction: resizing lives in the header row.
    let g = ui.max_rect();
    if !file.hscroll_x.is_empty() {
        file.hscroll_x[0] = (g.left(), g.right());
    }
    let stroke = ui.style().visuals.widgets.noninteractive.bg_stroke;
    if let Some(&last) = sep_offsets.last() {
        let clip = ui.clip_rect();
        let wide = egui::Rect::from_min_max(
            egui::pos2(clip.left(), clip.top().max(g.top())),
            egui::pos2(clip.left() + last + 8.0, clip.bottom().max(g.bottom())),
        );
        ui.set_clip_rect(wide);
        for &off in sep_offsets {
            ui.painter().line_segment(
                [
                    egui::pos2(g.left() + off, g.top()),
                    egui::pos2(g.left() + off, g.bottom() + 8.0),
                ],
                stroke,
            );
        }
        ui.set_clip_rect(clip);
    }
    // Clicking the row number selects the whole row (Excel-style); the
    // hit box covers the full cell plus the surrounding gap half.
    let hit = ui.max_rect().expand2(0.5 * ui.spacing().item_spacing);
    let resp = ui.interact(hit, ui.scope_id().with(("pq-rownum", pos)), Sense::click());
    if resp.clicked() {
        let shift = ui.input(|i| i.modifiers.shift);
        file.click_rownum(pos, shift);
    }
    // Right-click menu: insert an unsaved row above/below this one. The
    // actions are deferred (the closures released FileState long since).
    resp.context_menu(|ui| {
        if ui.button("insert row above").clicked() {
            events.push(RowEvent::InsertAbove(pos));
            ui.close();
        }
        if ui.button("insert row below").clicked() {
            events.push(RowEvent::InsertBelow(pos));
            ui.close();
        }
    });
    // Show the row's true file rowid when the page is fetched (stable under
    // sort); fall back to the view position while loading.
    let shown = file.grid.rowid_at(pos).unwrap_or(pos);
    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
        ui.add(
            Label::new(RichText::new(fmt_count(shown)).color(if selected {
                theme::TEXT
            } else {
                theme::TEXT_DIM
            }))
            .selectable(false)
            .sense(Sense::hover()),
        );
    });
}

fn draw_cell(
    ui: &mut Ui,
    file: &mut crate::app::FileState,
    pos: u64,
    col: usize,
    sel_rect: Option<(u64, u64, usize, usize)>,
    sel_head: Option<crate::app::Cell>,
) {
    let (r0, r1, c0, c1) = sel_rect.unwrap_or((u64::MAX, 0, usize::MAX, 0));
    let in_rect = pos >= r0 && pos <= r1 && col >= c0 && col <= c1;
    let head_here = sel_head.is_some_and(|h| h.pos == pos && h.col == col);
    // Column geometry for the horizontal edge scroll: the cell's content
    // x-range in the scroll content's coordinate space (constant per
    // column across rows; every visible row re-records the same value).
    if col + 1 < file.hscroll_x.len() {
        let mr = ui.max_rect();
        file.hscroll_x[col + 1] = (mr.left(), mr.right());
    }
    if in_rect {
        paint_row_bg(ui, theme::BG_SELECT);
    }

    if file
        .editing
        .as_ref()
        .is_some_and(|e| e.pos == pos && e.col == col)
    {
        draw_editor(ui, file);
        return;
    }

    let Some(cell) = file.grid.cell(pos, col) else {
        ui.label(RichText::new("\u{2026}").color(theme::NULL_DOT).size(11.0));
        return;
    };

    let ty = file.grid.schema.get(col).map(|s| s.ty);
    let numeric = matches!(ty, Some(ColType::Integer) | Some(ColType::Float));

    // Hit box: the full cell area PLUS half the spacing around it. The
    // visible gaps between cells are margins and row spacing, and a click
    // there used to select nothing. (Adjacent hit boxes overlap in the
    // middle of a gap; egui's tie-break is "last registered", so the
    // lower/right cell wins — every click lands in a cell.)
    let spacing = ui.spacing().item_spacing;
    let hit = ui.max_rect().expand2(0.5 * spacing);
    // The painted area stays snug around the value.
    let rect = ui.available_rect_before_wrap().shrink(1.0);
    let resp = ui.interact(
        hit,
        ui.scope_id().with(("pq-cell", pos, col)),
        Sense::click(),
    );

    // Backgrounds: edited marker, selection fill.
    if cell.edited {
        ui.painter().rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(2.0, rect.height())),
            0.0,
            theme::ACCENT,
        );
    }
    if in_rect {
        ui.painter().rect_filled(rect, 0.0, theme::BG_SELECT);
    }
    if head_here {
        ui.painter().rect_filled(rect, 0.0, theme::BG_SELECT_CELL);
    }

    // Text as a real widget (AT-SPI/screen-reader visible), placed into the
    // exact cell rect; right-aligned for numbers. NOT selectable: text
    // selection would swallow clicks and drag-select.
    let text = match cell.value {
        CellValue::Null => RichText::new("·").color(theme::NULL_DOT).size(13.0),
        ref v => RichText::new(v.display()).size(13.0).color(if cell.edited {
            theme::ACCENT_TEXT
        } else {
            theme::TEXT
        }),
    };
    let label = Label::new(text)
        .selectable(false)
        .sense(Sense::hover())
        .halign(if numeric { Align::Max } else { Align::Min });
    ui.put(rect, label);
    if head_here {
        ui.painter().rect_stroke(
            rect,
            0.0,
            egui::Stroke::new(1.5, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
    }

    // Drag select: while the primary button is held, every cell the pointer
    // passes over extends the rect. (is_pointer_button_down_on is only true
    // for the press-origin widget, which never extends.)
    let dragging = ui.input(|i| i.pointer.primary_down()) && ui.rect_contains_pointer(hit);
    if dragging {
        let shift = ui.input(|i| i.modifiers.shift);
        file.pointer_on_cell(pos, col, shift);
    }

    if resp.clicked() {
        let shift = ui.input(|i| i.modifiers.shift);
        file.click_cell(pos, col, shift);
    }
    if resp.double_clicked() {
        file.double_click_cell(pos, col);
    }
    if resp.secondary_clicked() {
        file.secondary_click_cell(pos, col);
    }
    resp.context_menu(|ui| {
        let value_text = file
            .grid
            .cell(pos, col)
            .map(|c| c.value.display())
            .unwrap_or_default();
        if ui.button("edit cell").clicked() {
            file.begin_edit_at(pos, col);
            ui.close();
        }
        if ui.button("set NULL").clicked() {
            if let Some(rowid) = file.grid.rowid_at(pos) {
                file.grid
                    .overlay
                    .set(rowid, col, crate::data::types::EditValue::Null);
            }
            ui.close();
        }
        if ui.button("copy value").clicked() {
            ui.ctx().copy_text(value_text);
            ui.close();
        }
    });
}

fn draw_editor(ui: &mut Ui, file: &mut crate::app::FileState) {
    let Some(edit) = file.editing.as_mut() else {
        return;
    };
    let width = ui.available_width().max(60.0);
    // Stable id: the true rowid does not shift as rows scroll or the view
    // is re-sorted.
    let editor = TextEdit::singleline(&mut edit.text)
        .id_salt(("pq-edit", edit.rowid, edit.col))
        .desired_width(width)
        // Center the text like the cell's own value.
        .align(egui::Align2::LEFT_CENTER)
        // The theme's TextEdit min height (interact_size) plus the frame
        // margin exceeds the row height: the box bled into the row below
        // and the text sat low (worse at 150% DPI). A small margin keeps
        // the natural height inside the cell.
        .margin(egui::Margin::symmetric(6, 0));
    // Put the box into the exact cell rect: laid out top-down it sat
    // below the row's text line and bled into the next row (the user's
    // "cell looks cut off when editing").
    let rect = ui.max_rect().shrink(1.0);
    let resp = ui.put(rect, editor);
    resp.request_focus();
    if resp.has_focus() {
        edit.had_focus = true;
    }
    if edit.created_frame == u64::MAX {
        edit.created_frame = ui.ctx().cumulative_frame_nr();
    }
    let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
    // Commit on Enter only after the creation frame: the Enter that STARTED
    // the edit is still in this frame's input state.
    let past_creation = ui.ctx().cumulative_frame_nr() > edit.created_frame;
    if resp.has_focus() && enter && past_creation {
        file.commit_editing();
    } else if resp.has_focus() && esc {
        file.editing = None;
    } else if edit.had_focus && resp.lost_focus() {
        // Clicked elsewhere / focus moved: commit like Excel does. Only
        // after the editor actually held focus at least once — a focus
        // race must not silently commit a half-open editor. A no-change
        // commit is a no-op; an invalid value keeps the editor.
        file.commit_editing();
    }
}

/// Apply deferred row-number inserts: allocate the row on FileState, then
/// sync the worker (new-row set, count, locate). Mirrors App::insert_row.
fn apply_row_events(
    file: &mut FileState,
    engine: &crate::data::engine::Engine,
    events: &mut [RowEvent],
) {
    for event in events {
        let (pos, above) = match event {
            RowEvent::InsertAbove(pos) => (*pos, true),
            RowEvent::InsertBelow(pos) => (*pos, false),
        };
        let Some(rowid) = file.grid.rowid_at(pos) else {
            continue; // page not loaded; nothing to anchor to
        };
        let anchor = if above {
            RowAnchor::Before(rowid)
        } else {
            RowAnchor::After(rowid)
        };
        let newid = file.begin_insert_row(anchor);
        engine.send(Job::SetNewRows {
            rows: file.new_rows_spec(),
        });
        engine.send(Job::Count {
            epoch: file.grid.cache.epoch(),
            filter: file.grid.filter.clone(),
        });
        file.count_pending = true;
        engine.send(Job::Locate {
            epoch: file.grid.cache.epoch(),
            rowid: newid,
            sort: file.grid.sort.clone(),
            filter: file.grid.filter.clone(),
        });
        file.pending_select = Some(newid);
    }
}

/// Excel-style column edge scroll: scroll just enough to bring the
/// column's content x-range into the viewport. A column already fully
/// visible is a no-op (None), so single steps never fight the user's
/// own scrolling; right moves reveal the column's right edge, left
/// moves its left edge.
fn edge_scroll_offset(x0: f32, x1: f32, offset: f32, span: f32, right: bool) -> Option<f32> {
    if span <= 0.0 {
        return None;
    }
    if right {
        if x1 <= offset + span {
            return None; // already fully visible
        }
        Some((x1 - span).max(0.0))
    } else {
        if x0 >= offset {
            return None;
        }
        Some(x0.max(0.0))
    }
}

/// Content-space x-range of a grid column, from last frame's recorded
/// cell geometry; synthesized by walking widths when the column was not
/// visible last frame (scrolled out or beyond the edge).
fn col_content_range(file: &FileState, visible_cols: &[usize], col: usize) -> Option<(f32, f32)> {
    let invalid = |r: (f32, f32)| !(r.0.is_finite() && r.1.is_finite());
    if let Some(r) = file.hscroll_x.get(col + 1)
        && !invalid(*r)
    {
        return Some(*r);
    }
    // Nearest recorded column in the visible list, to anchor a walk.
    // Nearest recorded column in the visible list anchors the walk; the
    // stride between two adjacent recorded columns sizes the steps.
    let target_pos_hint = match visible_cols.iter().position(|&c| c == col) {
        Some(p) => p as i64,
        None => return None,
    };
    let mut anchor: Option<(usize, (f32, f32))> = None; // (visible position, range)
    let mut stride: Option<f32> = None;
    for (vi, &c) in visible_cols.iter().enumerate() {
        let r = match file.hscroll_x.get(c + 1) {
            Some(r) if !invalid(*r) => *r,
            _ => continue,
        };
        if let Some((_apos, ar)) = anchor
            && stride.is_none()
        {
            stride = Some(r.0 - ar.0);
        }
        let better = match anchor {
            None => true,
            Some((apos, _)) => {
                (vi as i64 - target_pos_hint).abs() < (apos as i64 - target_pos_hint).abs()
            }
        };
        if better {
            anchor = Some((vi, r));
        }
    }
    let target_pos = target_pos_hint as usize;
    let (apos, ar) = anchor?;
    let dir = (target_pos as f32 - apos as f32).signum();
    let stride = stride.unwrap_or((ar.1 - ar.0) + 16.0).abs().max(1.0) * dir;
    let x0 = ar.0 + stride * (target_pos as f32 - apos as f32).abs();
    let w = file
        .grid
        .col_widths
        .get(col)
        .copied()
        .unwrap_or(crate::data::model::DEFAULT_COL_WIDTH);
    Some((x0, x0 + w))
}

fn paint_row_bg(ui: &mut Ui, color: Color32) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().rect_filled(rect, 0.0, color);
}

fn empty_state(ui: &mut Ui, file: &mut crate::app::FileState) {
    ui.centered_and_justified(|ui| {
        let msg = if file.grid.filter.is_some() {
            "No rows match the filter."
        } else {
            "This file has no rows."
        };
        ui.label(RichText::new(msg).color(theme::TEXT_DIM).size(14.0));
    });
}

#[cfg(test)]
mod hscroll_tests {
    use super::*;

    #[test]
    fn edge_scroll_reveals_column_right_edge() {
        // Viewport 847pt at offset 0; column c5 spans 834..973: scrolling
        // right must reveal its right edge.
        assert!((edge_scroll_offset(834.0, 973.0, 0.0, 847.0, true).unwrap() - 126.0).abs() < 0.01);
        // Fully visible column: no scroll at all (Excel behavior).
        assert_eq!(edge_scroll_offset(100.0, 200.0, 0.0, 847.0, true), None);
        // Already revealed by earlier scrolling: no scroll.
        assert_eq!(edge_scroll_offset(100.0, 200.0, 150.0, 847.0, true), None);
        // Left move: the column's left edge becomes the view's left edge.
        assert_eq!(
            edge_scroll_offset(300.0, 439.0, 400.0, 847.0, false),
            Some(300.0)
        );
        // Left move on a column already left of the viewport start: no scroll.
        assert_eq!(edge_scroll_offset(300.0, 439.0, 200.0, 847.0, false), None);
        // Column 0: already at the left edge.
        assert_eq!(edge_scroll_offset(0.0, 139.0, 0.0, 847.0, false), None);
    }
}
