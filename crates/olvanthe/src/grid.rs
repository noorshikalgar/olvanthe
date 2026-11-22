//! The results grid: a virtual table over [`olv_grid::ResultSet`].

use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_drivers::Value;
use olv_grid::ResultSet;

use crate::colors;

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

    pub fn push_rows(&mut self, rows: Vec<Vec<Value>>) {
        let first_batch = self.result.rows.is_empty();
        self.result.push_rows(rows);
        if first_batch {
            // Size columns from the first rows; later batches keep the widths.
            self.widths = (0..self.result.columns.len())
                .map(|c| self.result.column_width(c, 7.4))
                .collect();
        }
    }
}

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
            .font_family("JetBrains Mono")
            .text_size(px(12.5))
            .when(numeric, |d| d.text_right())
            .when(is_null, |d| d.italic().text_color(colors::text_muted()))
            .child(text)
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        Some(self.result.cell_text(row_ix, col_ix).into())
    }
}
