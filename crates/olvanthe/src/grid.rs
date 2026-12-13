//! The results grid: a virtual table over [`olv_grid::ResultSet`].

use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_drivers::Value;
use olv_grid::ResultSet;

use crate::colors;
use crate::colors::type_scale as ts;

#[derive(Default)]
pub struct ResultDelegate {
    pub result: ResultSet,
    widths: Vec<f32>,
}

impl ResultDelegate {
    pub fn reset(&mut self, columns: Vec<olv_drivers::Column>) {
        self.result = ResultSet::new(columns);
        self.widths.clear();
    }

    /// Takes the result out (for another result tab), leaving it empty.
    pub fn take(&mut self) -> ResultSet {
        self.widths.clear();
        std::mem::take(&mut self.result)
    }

    /// Shows a finished result again, sized from its first rows.
    pub fn load(&mut self, result: ResultSet) {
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

impl TableDelegate for ResultDelegate {
    fn columns_count(&self, _: &App) -> usize {
        self.result.columns.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.result.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let c = &self.result.columns[col_ix];
        let width = self.widths.get(col_ix).copied().unwrap_or(120.);
        let col = Column::new(format!("c{col_ix}"), c.name.clone()).width(px(width));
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

    use gpui_kit::component::table::{DataTable, TableState};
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
}
