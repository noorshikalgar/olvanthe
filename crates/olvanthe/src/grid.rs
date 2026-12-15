//! The results grid: a virtual table over [`olv_grid::ResultSet`].

use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_drivers::Value;
use olv_grid::ResultSet;

use crate::colors;
use crate::colors::type_scale as ts;

/// Asks for the next page when the grid is scrolled near its end.
pub type LoadMore = std::rc::Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Default)]
pub struct ResultDelegate {
    pub result: ResultSet,
    widths: Vec<f32>,
    /// More rows wait on the server: scrolling near the end loads them.
    pub has_more: bool,
    pub on_load_more: Option<LoadMore>,
}

/// Rows from the end at which scrolling asks for the next page.
const LOAD_MORE_AT: usize = 60;

impl ResultDelegate {
    pub fn reset(&mut self, columns: Vec<olv_drivers::Column>) {
        self.result = ResultSet::new(columns);
        self.widths.clear();
        self.has_more = false;
    }

    /// Takes the result out (for another result tab), leaving it empty.
    pub fn take(&mut self) -> ResultSet {
        self.widths.clear();
        self.has_more = false;
        std::mem::take(&mut self.result)
    }

    /// Shows a finished result again, sized from its first rows.
    pub fn load(&mut self, result: ResultSet) {
        self.has_more = false;
        self.result = result;
        self.widths = (0..self.result.columns.len())
            .map(|c| self.result.column_width(c, MONO_ADVANCE))
            .collect();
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
        self.result.columns.len()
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
        self.result.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let c = &self.result.columns[col_ix];
        let width = self.widths.get(col_ix).copied().unwrap_or(120.);
        let mut col = Column::new(format!("c{col_ix}"), c.name.clone()).width(px(width));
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
        let numeric = self.result.columns.get(col_ix).is_some_and(|c| c.numeric);
        let is_null = self
            .result
            .value(row_ix, col_ix)
            .is_some_and(Value::is_null);
        let text = self.result.cell_text(row_ix, col_ix);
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
            .child(text)
    }

    /// Column names in the UI font, one step quieter than the data.
    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let c = &self.result.columns[col_ix];
        div()
            .w_full()
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .text_size(px(ts::SMALL))
            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
            .text_color(colors::text_soft())
            .when(c.numeric, |d| d.text_right().pr_1())
            .child(c.name.clone())
    }

    /// Double-click on a column's edge: as wide as its longest value (first
    /// rows, up to FIT_MAX_CHARS) or its name, whichever is wider.
    fn fit_column(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> Option<Pixels> {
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

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.result.cell_text(row_ix, col_ix).into())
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
                let auto = t.col_width(1).unwrap();
                assert!(
                    (f32::from(auto) - (48. * super::MONO_ADVANCE + 24.)).abs() < 0.5,
                    "automatic width stops at 48 chars: {auto:?}"
                );
                let id = t.delegate().column(0, cx);
                assert!(id.fixed.is_some(), "a narrow first column is pinned");
                let text = t.delegate().column(1, cx);
                assert!(text.fixed.is_none());
                assert!(t.fit_col(1, window, cx), "the grid answers a fit");
                let fitted = t.col_width(1).unwrap();
                assert!(
                    f32::from(fitted) > 120. * super::MONO_ADVANCE,
                    "fitted to all 120 chars: {fitted:?}"
                );
            });
        })
        .unwrap();
    }
}
