//! The results grid: a virtual table over [`olv_grid::ResultSet`].

use gpui_kit::component::h_flex;
use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::sync::Arc;

use olv_drivers::Value;
use olv_grid::view::{Filter, Sort};
use olv_grid::ResultSet;

use crate::colors;
use crate::colors::type_scale as ts;
use crate::icons;

/// Asks for the next page when the grid is scrolled near its end.
pub type LoadMore = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;

/// A click on a column's header (data column): the workspace sorts.
pub type OnSort = std::rc::Rc<dyn Fn(usize, &mut Window, &mut App)>;

#[derive(Default)]
pub struct ResultDelegate {
    pub result: ResultSet,
    widths: Vec<f32>,
    /// More rows wait on the server: scrolling near the end loads them.
    pub has_more: bool,
    pub on_load_more: Option<LoadMore>,
    pub on_sort: Option<OnSort>,
    /// Sorted here, by this column.
    pub sort: Option<Sort>,
    /// The rows came sorted from the server (the query ran again with
    /// ORDER BY). Kept by `reset`: the workspace sets and clears it.
    pub server_sort: Option<Sort>,
    /// Only rows that match, here.
    pub filter: Option<Filter>,
    /// The rows shown, in order (row numbers into `result.rows`), while
    /// sorted or filtered; `None` = all, as the server sent them.
    pub view: Option<Arc<Vec<u32>>>,
    /// Edits waiting to be saved, when this result can be edited (DB-2).
    pub edit: Option<crate::grid_edit::EditState>,
}

/// The grid's first column is the row number; data column `c` is grid
/// column `c + 1`. Everything outside the grid speaks data columns.
pub const NUMBER_COLS: usize = 1;

/// The data column behind a grid column (None for the row number).
pub fn data_col(grid_col: usize) -> Option<usize> {
    grid_col.checked_sub(NUMBER_COLS)
}

/// The grid column showing a data column.
pub fn grid_col(data_col: usize) -> usize {
    data_col + NUMBER_COLS
}

/// The row number column: as wide as the largest number (at least three
/// digits, so it does not jump while the first pages stream in).
fn number_width(rows: usize) -> f32 {
    let digits = thousands_len(rows.max(999));
    digits as f32 * MONO_ADVANCE + 18.
}

/// Characters in `n` written with thousands separators ("17,000" = 6).
fn thousands_len(n: usize) -> usize {
    let d = n.to_string().len();
    d + (d - 1) / 3
}

/// Rows from the end at which scrolling asks for the next page.
const LOAD_MORE_AT: usize = 60;

impl ResultDelegate {
    pub fn reset(&mut self, columns: Vec<olv_drivers::Column>) {
        self.edit = None;
        self.result = ResultSet::new(columns);
        self.widths.clear();
        self.has_more = false;
        self.clear_view();
    }

    /// Takes the result out (for another result tab), leaving it empty.
    pub fn take(&mut self) -> ResultSet {
        self.edit = None;
        self.widths.clear();
        self.has_more = false;
        self.clear_view();
        std::mem::take(&mut self.result)
    }

    /// Shows a finished result again, sized from its first rows.
    pub fn load(&mut self, result: ResultSet) {
        self.edit = None;
        self.has_more = false;
        self.clear_view();
        self.result = result;
        self.widths = (0..self.result.columns.len())
            .map(|c| self.result.column_width(c, MONO_ADVANCE))
            .collect();
    }

    /// Back to every row in the server's order.
    pub fn clear_view(&mut self) {
        self.sort = None;
        self.filter = None;
        self.view = None;
    }

    /// Rows on screen (after the filter).
    pub fn shown(&self) -> usize {
        match &self.view {
            Some(v) => v.len(),
            None => self.result.rows.len(),
        }
    }

    /// The row in `result.rows` behind a row on screen.
    pub fn data_row(&self, shown: usize) -> Option<usize> {
        match &self.view {
            Some(v) => v.get(shown).map(|&i| i as usize),
            None => (shown < self.result.rows.len()).then_some(shown),
        }
    }

    /// A cell by its place on screen.
    pub fn value(&self, shown: usize, col: usize) -> Option<&Value> {
        self.result.value(self.data_row(shown)?, col)
    }

    /// A row by its place on screen.
    pub fn row(&self, shown: usize) -> Option<&Vec<Value>> {
        self.result.rows.get(self.data_row(shown)?)
    }

    /// The rows on screen, in order.
    pub fn shown_rows(&self) -> Box<dyn Iterator<Item = &Vec<Value>> + '_> {
        match &self.view {
            Some(v) => Box::new(v.iter().filter_map(|&i| self.result.rows.get(i as usize))),
            None => Box::new(self.result.rows.iter()),
        }
    }

    pub fn push_rows(&mut self, rows: Vec<Vec<Value>>) {
        let first_batch = self.result.rows.is_empty();
        self.result.push_rows(rows);
        if first_batch {
            // Size columns from the first rows; later batches keep the widths.
            self.widths = (0..self.result.columns.len())
                .map(|c| self.result.column_width(c, MONO_ADVANCE))
                .collect();
        }
    }
}

/// "17,000": row numbers read like the footer's counts.
fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Width of one monospace character at the grid size (0.6 em at 13 px),
/// for sizing columns from their text.
pub const MONO_ADVANCE: f32 = 7.8;

/// A first column at most this wide (an id, a code) stays pinned on the left
/// while the rest scroll sideways, so a row is still known on column 30.
pub const PIN_FIRST_MAX: f32 = 160.;

/// Double-click on a column edge fits it to its text up to this many
/// characters (the automatic width stops at 48); longer values stay cut,
/// with the whole value in the Value panel.
const FIT_MAX_CHARS: usize = 160;
/// Rows read when fitting a column by double-click.
const FIT_ROWS: usize = 2_000;

impl TableDelegate for ResultDelegate {
    fn columns_count(&self, _: &App) -> usize {
        match self.result.columns.len() {
            0 => 0,
            n => n + NUMBER_COLS,
        }
    }

    fn has_more(&self, _: &App) -> bool {
        self.has_more && self.on_load_more.is_some()
    }

    fn load_more_threshold(&self) -> usize {
        LOAD_MORE_AT
    }

    fn load_more(&mut self, window: &mut Window, cx: &mut Context<TableState<Self>>) {
        if !self.has_more {
            return;
        }
        // Once per page: the workspace turns it back on when the page lands.
        self.has_more = false;
        if let Some(f) = self.on_load_more.clone() {
            // Later, outside this table's update: the workspace updates it.
            window.defer(cx, move |window, cx| f(window, cx));
        }
    }

    fn rows_count(&self, _: &App) -> usize {
        self.shown()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let Some(col_ix) = data_col(col_ix) else {
            // Row numbers: pinned, not part of the selection.
            return Column::new("row-number", "#")
                .width(px(number_width(self.shown())))
                .fixed_left()
                .text_right()
                .resizable(false)
                .movable(false)
                .selectable(false);
        };
        let c = &self.result.columns[col_ix];
        let width = self.widths.get(col_ix).copied().unwrap_or(120.);
        let mut col = Column::new(format!("c{col_ix}"), c.name.clone()).width(px(width));
        // After the row numbers, so both stay on the left.
        if col_ix == 0 && width <= PIN_FIRST_MAX && self.result.columns.len() > 1 {
            col = col.fixed_left();
        }
        if c.numeric {
            col.text_right()
        } else {
            col
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(col_ix) = data_col(col_ix) else {
            return div()
                .debug_selector(move || format!("rownum-{row_ix}"))
                .w_full()
                .text_right()
                .pr_1()
                .whitespace_nowrap()
                .font_family(crate::fonts::mono())
                .text_size(px(ts::MONO))
                .text_color(colors::text_muted())
                .child(thousands(row_ix + 1))
                .into_any_element();
        };
        let numeric = self.result.columns.get(col_ix).is_some_and(|c| c.numeric);
        // Edits waiting to be saved: changed (amber), new row (green),
        // deleted row (struck through on red).
        let (changed, added, deleted) = match (&self.edit, self.data_row(row_ix)) {
            (Some(e), Some(r)) => (
                e.changed.contains(&(r, col_ix)),
                e.added.contains(&r),
                e.deleted.contains(&r),
            ),
            _ => (false, false, false),
        };
        let value = self.value(row_ix, col_ix);
        let is_null = value.is_some_and(Value::is_null);
        let text = value.map(olv_grid::display_text).unwrap_or_default();
        div()
            .debug_selector(move || format!("cell-{row_ix}-{col_ix}"))
            .w_full()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .font_family(crate::fonts::mono())
            .text_size(px(ts::MONO))
            // Right-aligned numbers keep clear of the next column's text.
            .when(numeric, |d| d.text_right().pr_1())
            .when(is_null, |d| d.italic().text_color(colors::text_muted()))
            .when(changed && !deleted && !added, |d| d.bg(colors::warn_soft()).text_color(colors::warn()))
            .when(deleted, |d| d.line_through().text_color(colors::text_muted()))
            .child(text)
            .into_any_element()
    }

    /// A new row is green, a row marked for deletion red, until Save.
    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let (added, deleted) = match (&self.edit, self.data_row(row_ix)) {
            (Some(e), Some(r)) => (e.added.contains(&r), e.deleted.contains(&r)),
            _ => (false, false),
        };
        div()
            .id(("row", row_ix))
            .when(added && !deleted, |d| d.bg(colors::ok_soft()))
            .when(deleted, |d| d.bg(colors::error_soft()))
    }

    /// Column names in the UI font, one step quieter than the data.
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(col_ix) = data_col(col_ix) else {
            return div()
                .w_full()
                .text_right()
                .pr_1()
                .text_size(px(ts::SMALL))
                .text_color(colors::text_muted())
                .child("#")
                .into_any_element();
        };
        let c = &self.result.columns[col_ix];
        let sorted = self.sort.or(self.server_sort).filter(|s| s.col == col_ix);
        let on_sort = self.on_sort.clone();
        // Hover: the type (shown nowhere else in the grid) and what a click
        // does next.
        let tip: SharedString = {
            let next = match sorted {
                None => "Click to sort A to Z",
                Some(s) if !s.descending => "Click to sort Z to A",
                Some(_) => "Click to show as sent",
            };
            let ty = if c.type_name.is_empty() { String::new() } else { format!(" · {}", c.type_name) };
            match on_sort {
                Some(_) => format!("{}{ty}\n{next}", c.name),
                None => format!("{}{ty}", c.name),
            }
            .into()
        };
        let name = div()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .child(c.name.clone());
        // The whole header sorts: ascending, descending, then as sent.
        h_flex()
            .id(("sort-col", col_ix))
            .debug_selector(move || format!("th-{col_ix}"))
            .w_full()
            .gap_1()
            .text_size(px(ts::SMALL))
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(colors::text_soft())
            .when(c.numeric, |d| d.justify_end().pr_1())
            .when(on_sort.is_some(), |d| d.cursor_pointer())
            .tooltip(move |w, cx| crate::menu_state::Tip::new(tip.clone()).build(w, cx))
            .child(name)
            .when_some(sorted, |d, s| {
                let icon = match s.descending {
                    true => icons::sort_down(),
                    false => icons::sort_up(),
                };
                d.child(
                    div()
                        .debug_selector(move || format!("sorted-{col_ix}"))
                        .flex_shrink_0()
                        .text_color(colors::accent())
                        .child(icon.size(px(12.))),
                )
            })
            .on_click(move |_, window, cx| {
                if let Some(f) = &on_sort {
                    cx.stop_propagation();
                    f(col_ix, window, cx);
                }
            })
            .into_any_element()
    }

    /// Double-click on a column's edge: as wide as its longest value (first
    /// rows, up to FIT_MAX_CHARS) or its name, whichever is wider.
    fn fit_column(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
        let col_ix = data_col(col_ix)?;
        let header = self.result.columns.get(col_ix)?.name.chars().count() + 2;
        let longest = self
            .result
            .rows
            .iter()
            .take(FIT_ROWS)
            .map(|r| {
                r.get(col_ix)
                    .map_or(0, |v| olv_grid::display_text(v).chars().count())
            })
            .max()
            .unwrap_or(0);
        let chars = header.max(longest).clamp(4, FIT_MAX_CHARS);
        Some(px(chars as f32 * MONO_ADVANCE))
    }

    /// No rows: a filter that matches none says so in words.
    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let filtered = !self.result.rows.is_empty() && self.view.is_some();
        h_flex()
            .size_full()
            .justify_center()
            .gap_2()
            .text_size(px(ts::BODY))
            .text_color(colors::text_muted())
            .when(filtered, |d| {
                d.debug_selector(|| "no-match".into())
                    .child(icons::filter_off().size(px(16.)))
                    .child("No loaded row matches the filter.")
            })
            .into_any_element()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(match data_col(col_ix) {
            Some(c) => self
                .value(row_ix, c)
                .map(olv_grid::display_text)
                .unwrap_or_default()
                .into(),
            None => format!("row {}", row_ix + 1).into(),
        })
    }
}

#[cfg(test)]
mod tests {
    //! v0.1 gate: a 1,000,000-row result must scroll without dropped frames.
    //! Heavy (about 300 MB of rows), so it is ignored by default. Run with:
    //! `cargo test --release -p olvanthe grid_scrolls_a_million_rows -- --ignored --nocapture`

    use std::time::{Duration, Instant};

    use gpui_kit::component::table::{DataTable, TableDelegate as _, TableState};
    use gpui_kit::component::Sizable;
    use gpui_kit::{
        size, App, AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render,
        Styled as _, TestAppContext, Window,
    };
    use olv_drivers::{Column, Value};

    use super::ResultDelegate;

    const ROWS: usize = 1_000_000;
    const FRAMES: usize = 300;

    struct GridView {
        table: Entity<TableState<ResultDelegate>>,
    }

    impl Render for GridView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui_kit::div().size_full().child(
                DataTable::new(&self.table)
                    .small()
                    .stripe(true)
                    .bordered(false),
            )
        }
    }

    fn million_rows() -> ResultDelegate {
        let mut d = ResultDelegate::default();
        d.reset(vec![
            Column::new("id", "int8"),
            Column::new("status", "text"),
            Column::new("amount", "numeric"),
            Column::new("email", "text"),
            Column::new("created_at", "timestamptz"),
        ]);
        let statuses = ["paid", "pending", "cancelled"];
        let rows = (0..ROWS)
            .map(|i| {
                vec![
                    Value::Int(i as i64),
                    Value::Text(statuses[i % 3].into()),
                    Value::Float((i % 997) as f64 * 1.37),
                    if i % 11 == 0 {
                        Value::Null
                    } else {
                        Value::Text(format!("user{i}@example.com"))
                    },
                    Value::Text(format!("2026-01-{:02} 10:{:02}:00", i % 28 + 1, i % 60)),
                ]
            })
            .collect();
        d.push_rows(rows);
        d
    }

    #[gpui::test]
    #[ignore]
    fn grid_scrolls_a_million_rows(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.add_window(|window, cx| GridView {
            table: cx.new(|cx| TableState::new(million_rows(), window, cx)),
        });
        cx.simulate_window_resize(window.into(), size(gpui_kit::px(1440.), gpui_kit::px(900.)));
        cx.run_until_parked();
        let table = window.update(cx, |v, _, _| v.table.clone()).unwrap();

        let mut times: Vec<Duration> = Vec::with_capacity(FRAMES);
        for frame in 0..FRAMES + 20 {
            // `update_window` does not lease the root view, so drawing it is allowed.
            cx.update_window(window.into(), |_, window, cx: &mut App| {
                // Jump around the whole range, like dragging the scrollbar.
                let row = (frame * 7_919 * 131) % (ROWS - 40);
                table.update(cx, |t, cx| t.scroll_to_row(row, cx));
                window.refresh();
                let start = Instant::now();
                window.draw(cx).clear(cx);
                if frame >= 20 {
                    times.push(start.elapsed());
                }
            })
            .unwrap();
        }
        times.sort();
        let median = times[times.len() / 2];
        let p95 = times[times.len() * 95 / 100];
        let worst = *times.last().unwrap();
        println!(
            "1M-row grid, {FRAMES} frames: median {:.2} ms, p95 {:.2} ms, worst {:.2} ms",
            median.as_secs_f64() * 1e3,
            p95.as_secs_f64() * 1e3,
            worst.as_secs_f64() * 1e3
        );
        // A 60 fps frame is 16.7 ms; drawing must fit well inside it.
        assert!(
            p95 < Duration::from_millis(16),
            "p95 frame {p95:?} is over budget"
        );
    }
    /// 40 columns of long text: automatic widths stop at 48 characters, a
    /// narrow id column is pinned, and double-clicking an edge fits the full
    /// text (up to 160 characters).
    #[gpui::test]
    fn wide_results_pin_the_id_and_fit_on_request(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mut d = ResultDelegate::default();
        let mut cols = vec![Column::new("id", "int8")];
        cols.extend((1..40).map(|i| Column::new(format!("text_{i}"), "text")));
        d.reset(cols);
        let rows = (0..50)
            .map(|r| {
                let mut v = vec![Value::Int(r)];
                v.extend((1..40).map(|_| Value::Text("y".repeat(120))));
                v
            })
            .collect();
        d.push_rows(rows);
        let window = cx.add_window(|window, cx| GridView {
            table: cx.new(|cx| TableState::new(d, window, cx)),
        });
        cx.run_until_parked();
        let table = window.update(cx, |v, _, _| v.table.clone()).unwrap();
        cx.update_window(window.into(), |_, window, cx: &mut App| {
            table.update(cx, |t, cx| {
                // Grid column 0 is the row number; data starts at 1.
                let num = t.delegate().column(0, cx);
                assert!(num.fixed.is_some(), "row numbers are pinned");
                assert!(!num.selectable, "and not part of the selection");
                let auto = t.col_width(2).unwrap();
                assert!(
                    (f32::from(auto) - (48. * super::MONO_ADVANCE + 24.)).abs() < 0.5,
                    "automatic width stops at 48 chars: {auto:?}"
                );
                let id = t.delegate().column(1, cx);
                assert!(id.fixed.is_some(), "a narrow first column is pinned");
                let text = t.delegate().column(2, cx);
                assert!(text.fixed.is_none());
                assert!(!t.fit_col(0, window, cx), "row numbers do not fit");
                assert!(t.fit_col(2, window, cx), "the grid answers a fit");
                let fitted = t.col_width(2).unwrap();
                assert!(
                    f32::from(fitted) > 120. * super::MONO_ADVANCE,
                    "fitted to all 120 chars: {fitted:?}"
                );
            });
        })
        .unwrap();
    }
}
