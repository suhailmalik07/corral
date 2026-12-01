//! Pure filtering and sorting for the Requests table.
//!
//! Kept out of the renderer so the behaviour can be unit-tested without a
//! window: search across id/client/status, status chips, and column sorting.

use corral_dashboard::model::{RequestRecord, StatusClass};

/// Status filter chips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFilter {
    All,
    Ok,
    Client,
    Server,
    Error,
}

impl StatusFilter {
    pub const ALL: [StatusFilter; 5] = [
        StatusFilter::All,
        StatusFilter::Ok,
        StatusFilter::Client,
        StatusFilter::Server,
        StatusFilter::Error,
    ];

    pub fn label(self) -> &'static str {
        match self {
            StatusFilter::All => "all",
            StatusFilter::Ok => "2xx",
            StatusFilter::Client => "4xx",
            StatusFilter::Server => "5xx",
            StatusFilter::Error => "err",
        }
    }

    pub fn matches(self, class: StatusClass) -> bool {
        matches!(
            (self, class),
            (StatusFilter::All, _)
                | (StatusFilter::Ok, StatusClass::Success)
                | (StatusFilter::Client, StatusClass::ClientError)
                | (StatusFilter::Server, StatusClass::ServerError)
                | (StatusFilter::Error, StatusClass::Error)
        )
    }
}

/// Sortable columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Time,
    Ms,
    Ttft,
    Tps,
    Tokens,
}

impl SortKey {
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Time => "time",
            SortKey::Ms => "ms",
            SortKey::Ttft => "ttft",
            SortKey::Tps => "tok/s",
            SortKey::Tokens => "tokens",
        }
    }
}

/// Everything the table toolbar mutates.
#[derive(Debug, Clone)]
pub struct RequestsView {
    pub search: String,
    pub filter: StatusFilter,
    pub sort: SortKey,
    /// Descending (newest/largest first).
    pub desc: bool,
    /// Selected request id, shown in the detail drawer.
    pub selected: Option<String>,
}

impl Default for RequestsView {
    fn default() -> Self {
        RequestsView {
            search: String::new(),
            filter: StatusFilter::All,
            sort: SortKey::Time,
            desc: true,
            selected: None,
        }
    }
}

impl RequestsView {
    /// Click a column header. A new column starts descending; re-clicking the
    /// active column flips the direction.
    pub fn sort_by(&mut self, key: SortKey) {
        if self.sort == key {
            self.desc = !self.desc;
        } else {
            self.sort = key;
            self.desc = true;
        }
    }

    /// `true` when the row matches the search box and chip.
    pub fn matches(&self, record: &RequestRecord) -> bool {
        if !self.filter.matches(record.status_class()) {
            return false;
        }
        let needle = self.search.trim().to_lowercase();
        if needle.is_empty() {
            return true;
        }
        record.id.to_lowercase().contains(&needle)
            || record.client.to_lowercase().contains(&needle)
            || record.status.to_lowercase().contains(&needle)
    }
}

// ---------------------------------------------------------------------------
// Column model
// ---------------------------------------------------------------------------

/// Right-hand gutter so the last column never touches the card edge.
pub const TABLE_GUTTER: f32 = 20.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Time,
    Id,
    Client,
    Status,
    Ms,
    Ttft,
    Tps,
    Prompt,
    Tokens,
    Ret,
}

#[derive(Debug, Clone, Copy)]
pub struct ColumnSpec {
    pub column: Column,
    pub header: &'static str,
    pub width: f32,
    pub sort: Option<SortKey>,
    pub numeric: bool,
}

#[derive(Debug, Clone)]
pub struct TableLayout {
    pub columns: Vec<ColumnSpec>,
    pub content_width: f32,
    pub gutter: f32,
}

#[allow(dead_code)] // width queries are used by the layout tests/future drawer
impl TableLayout {
    pub fn width_of(&self, column: Column) -> Option<f32> {
        self.columns
            .iter()
            .find(|c| c.column == column)
            .map(|c| c.width)
    }

    pub fn has(&self, column: Column) -> bool {
        self.columns.iter().any(|c| c.column == column)
    }

    /// Column widths + the right gutter.
    pub fn total_width(&self) -> f32 {
        self.content_width + self.gutter
    }
}

/// Compute the fixed/flex table layout from the available card width.
///
/// `time/status/ms/ttft/tok/s/prompt/tokens/ret` have base widths; `id` and
/// `client` share the remaining space (id 55%, client 45%) up to 280/150px
/// caps. The surplus after the caps is distributed over the numeric columns so
/// the grid spans the card without a middle hole. As the card narrows, optional
/// columns drop in order: `client`, then `prompt`, then `ret`.
pub fn table_layout(available_width: f32) -> TableLayout {
    let available = available_width.max(120.0);
    let gutter = TABLE_GUTTER.min(available * 0.15);
    let content = (available - gutter).max(40.0);
    let compact = content < 560.0;

    let time_w = if compact { 56.0 } else { 64.0 };
    let status_w = if compact { 56.0 } else { 64.0 };
    let ms_w = if compact { 56.0 } else { 64.0 };
    let ttft_w = if compact { 56.0 } else { 64.0 };
    let tps_w = if compact { 52.0 } else { 60.0 };
    let tokens_w = if compact { 70.0 } else { 86.0 };
    let prompt_w = if compact { 110.0 } else { 150.0 };
    let ret_w = if compact { 34.0 } else { 40.0 };

    // Core columns are always present; `id` always gets at least `min_id`.
    let core_fixed = time_w + status_w + ms_w + ttft_w + tps_w + tokens_w;
    let min_id = if compact { 48.0 } else { 140.0 };
    let min_client = if compact { 70.0 } else { 100.0 };

    // Keep the widest optional set that leaves room for the id column.
    let fits = |client: bool, prompt: bool, ret: bool| {
        let optional = if client { min_client } else { 0.0 }
            + if prompt { prompt_w } else { 0.0 }
            + if ret { ret_w } else { 0.0 };
        core_fixed + optional + min_id <= content
    };
    let mut show_client = true;
    let mut show_prompt = true;
    let mut show_ret = true;
    if !fits(show_client, show_prompt, show_ret) {
        show_client = false;
        if !fits(show_client, show_prompt, show_ret) {
            show_prompt = false;
            if !fits(show_client, show_prompt, show_ret) {
                show_ret = false;
            }
        }
    }

    let fixed =
        core_fixed + if show_prompt { prompt_w } else { 0.0 } + if show_ret { ret_w } else { 0.0 };
    let flex = (content - fixed).max(0.0);
    // Cap id/client, then give the surplus to the numeric columns so the row
    // still spans the card instead of leaving a hole in the middle.
    let (id_w, client_w) = if show_client {
        ((flex * 0.55).min(280.0), (flex * 0.45).min(150.0))
    } else {
        (flex.min(280.0), 0.0)
    };
    let surplus = (flex - id_w - client_w).max(0.0);
    let numeric_count =
        5.0 + if show_prompt { 1.0 } else { 0.0 } + if show_ret { 1.0 } else { 0.0 };
    let share = (surplus / numeric_count).floor();
    let remainder = surplus - share * numeric_count;
    let status_w = status_w + share;
    let ms_w = ms_w + share;
    let ttft_w = ttft_w + share;
    let tps_w = tps_w + share;
    let prompt_w = prompt_w + share;
    let tokens_w = tokens_w + share + remainder;
    let ret_w = ret_w + if show_ret { share } else { 0.0 };

    let mut columns = Vec::with_capacity(10);
    columns.push(ColumnSpec {
        column: Column::Time,
        header: "time",
        width: time_w,
        sort: Some(SortKey::Time),
        numeric: false,
    });
    columns.push(ColumnSpec {
        column: Column::Id,
        header: "id",
        width: id_w,
        sort: None,
        numeric: false,
    });
    if show_client {
        columns.push(ColumnSpec {
            column: Column::Client,
            header: "client",
            width: client_w,
            sort: None,
            numeric: false,
        });
    }
    columns.push(ColumnSpec {
        column: Column::Status,
        header: "status",
        width: status_w,
        sort: None,
        numeric: false,
    });
    columns.push(ColumnSpec {
        column: Column::Ms,
        header: "ms",
        width: ms_w,
        sort: Some(SortKey::Ms),
        numeric: true,
    });
    columns.push(ColumnSpec {
        column: Column::Ttft,
        header: "ttft",
        width: ttft_w,
        sort: Some(SortKey::Ttft),
        numeric: true,
    });
    columns.push(ColumnSpec {
        column: Column::Tps,
        header: "tok/s",
        width: tps_w,
        sort: Some(SortKey::Tps),
        numeric: true,
    });
    if show_prompt {
        columns.push(ColumnSpec {
            column: Column::Prompt,
            header: "prompt",
            width: prompt_w,
            sort: None,
            numeric: true,
        });
    }
    columns.push(ColumnSpec {
        column: Column::Tokens,
        header: "tokens",
        width: tokens_w,
        sort: Some(SortKey::Tokens),
        numeric: true,
    });
    if show_ret {
        columns.push(ColumnSpec {
            column: Column::Ret,
            header: "ret",
            width: ret_w,
            sort: None,
            numeric: true,
        });
    }

    TableLayout {
        columns,
        content_width: content,
        gutter,
    }
}

/// Filter and sort a request ring. Stable tie-break on id keeps the table from
/// jumping between frames when values are equal.
pub fn visible<'a>(records: &'a [RequestRecord], view: &RequestsView) -> Vec<&'a RequestRecord> {
    let mut out: Vec<&RequestRecord> = records.iter().filter(|r| view.matches(r)).collect();
    out.sort_by(|a, b| {
        let ord = match view.sort {
            SortKey::Time => a.at_ms.cmp(&b.at_ms),
            SortKey::Ms => a.ms.total_cmp(&b.ms),
            SortKey::Ttft => a.ttft_ms.total_cmp(&b.ttft_ms),
            SortKey::Tps => a.decode_tps.total_cmp(&b.decode_tps),
            SortKey::Tokens => (a.prompt_tokens + a.completion_tokens)
                .cmp(&(b.prompt_tokens + b.completion_tokens)),
        };
        let ord = if view.desc { ord.reverse() } else { ord };
        ord.then_with(|| a.id.cmp(&b.id))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn rec(
        id: &str,
        client: &str,
        status: &str,
        ms: f64,
        ttft: f64,
        tps: f64,
        prompt: u64,
        completion: u64,
        at_ms: u64,
    ) -> RequestRecord {
        RequestRecord {
            id: id.to_string(),
            client: client.to_string(),
            model: "m".to_string(),
            path: "/v1/chat/completions".to_string(),
            stream: true,
            status: status.to_string(),
            ms,
            ttft_ms: ttft,
            decode_tps: tps,
            prompt_tokens: prompt,
            completion_tokens: completion,
            reasoning_tokens: 0,
            retries: 0,
            stripped: 0,
            at_ms,
        }
    }

    fn sample() -> Vec<RequestRecord> {
        vec![
            rec("ie-a", "opencode", "200", 1000.0, 100.0, 40.0, 10, 5, 3),
            rec("ie-b", "claude", "429", 200.0, 300.0, 10.0, 20, 1, 1),
            rec("ie-c", "curl", "500", 3000.0, 50.0, 80.0, 5, 50, 2),
            rec("ie-d", "opencode", "err", 50.0, 10.0, 0.0, 0, 0, 4),
        ]
    }

    #[test]
    fn search_matches_id_client_and_status() {
        let mut view = RequestsView {
            search: "claude".into(),
            ..RequestsView::default()
        };
        assert_eq!(visible(&sample(), &view).len(), 1);
        view.search = "IE-C".into();
        assert_eq!(visible(&sample(), &view)[0].id, "ie-c");
        view.search = "err".into();
        assert_eq!(visible(&sample(), &view)[0].id, "ie-d");
        view.search = "  ".into();
        assert_eq!(visible(&sample(), &view).len(), 4);
    }

    #[test]
    fn status_chips_filter_exactly() {
        let mut view = RequestsView {
            filter: StatusFilter::Ok,
            ..RequestsView::default()
        };
        assert_eq!(visible(&sample(), &view).len(), 1);
        view.filter = StatusFilter::Client;
        assert_eq!(visible(&sample(), &view)[0].id, "ie-b");
        view.filter = StatusFilter::Server;
        assert_eq!(visible(&sample(), &view)[0].id, "ie-c");
        view.filter = StatusFilter::Error;
        assert_eq!(visible(&sample(), &view)[0].id, "ie-d");
        view.filter = StatusFilter::All;
        assert_eq!(visible(&sample(), &view).len(), 4);
    }

    #[test]
    fn time_sort_defaults_to_newest_first() {
        let view = RequestsView::default();
        let records = sample();
        let ids: Vec<&str> = visible(&records, &view)
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(ids, ["ie-d", "ie-a", "ie-c", "ie-b"]);
    }

    #[test]
    fn numeric_sorts_ascending_and_descending() {
        let mut view = RequestsView {
            desc: false,
            sort: SortKey::Ms,
            ..RequestsView::default()
        };
        let records = sample();
        let asc: Vec<&str> = visible(&records, &view)
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(asc, ["ie-d", "ie-b", "ie-a", "ie-c"]);

        view.desc = true;
        let desc: Vec<&str> = visible(&records, &view)
            .iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(desc, ["ie-c", "ie-a", "ie-b", "ie-d"]);
    }

    #[test]
    fn tokens_sort_uses_prompt_plus_completion() {
        let mut view = RequestsView {
            desc: true,
            sort: SortKey::Tokens,
            ..RequestsView::default()
        };
        assert_eq!(visible(&sample(), &view)[0].id, "ie-c"); // 5 + 50
        view.desc = false;
        assert_eq!(visible(&sample(), &view)[0].id, "ie-d"); // 0 + 0
    }

    #[test]
    fn ttft_and_tps_sort() {
        let mut view = RequestsView {
            desc: false,
            sort: SortKey::Ttft,
            ..RequestsView::default()
        };
        assert_eq!(visible(&sample(), &view)[0].id, "ie-d");
        view.sort = SortKey::Tps;
        assert_eq!(visible(&sample(), &view)[0].id, "ie-d");
        view.desc = true;
        assert_eq!(visible(&sample(), &view)[0].id, "ie-c");
    }

    #[test]
    fn clicking_the_same_header_flips_direction() {
        let mut view = RequestsView::default();
        assert_eq!(view.sort, SortKey::Time);
        assert!(view.desc);
        view.sort_by(SortKey::Time);
        assert!(!view.desc);
        view.sort_by(SortKey::Ms);
        assert_eq!(view.sort, SortKey::Ms);
        assert!(view.desc);
    }

    #[test]
    fn table_layout_fits_at_common_window_widths() {
        // Main content width = window - outer margins (2*20) - rail 260 -
        // central padding (2*24).
        fn main_width(window: f32) -> f32 {
            window - 348.0
        }
        let mut wide_status = 0.0;
        let mut wide_tokens = 0.0;
        for window in [1920.0_f32, 1400.0, 1100.0] {
            let available = main_width(window);
            let layout = table_layout(available);
            assert!(
                layout.total_width() <= available + 0.01,
                "layout {} > available {} at {window}",
                layout.total_width(),
                available
            );
            assert!(
                layout.has(Column::Prompt),
                "prompt should survive at {window}"
            );
            assert!(layout.has(Column::Ret), "ret should survive at {window}");
            assert!(layout.width_of(Column::Id).unwrap() > 40.0);
            assert!(layout.width_of(Column::Id).unwrap() <= 280.01);
            if window >= 1400.0 {
                assert!(
                    layout.has(Column::Client),
                    "client should survive at {window}"
                );
                assert!(layout.width_of(Column::Client).unwrap() <= 150.01);
                assert_eq!(layout.columns.len(), 10, "no spacer column");
            } else {
                // At 1100px the prompt column is more valuable than client.
                assert!(
                    !layout.has(Column::Client),
                    "client should make way for prompt at {window}"
                );
                assert_eq!(layout.columns.len(), 9, "no spacer column");
            }
            if window == 1920.0 {
                wide_status = layout.width_of(Column::Status).unwrap();
                wide_tokens = layout.width_of(Column::Tokens).unwrap();
            }
        }
        // The numeric block absorbs the surplus: ~139px per column at 1920.
        let narrow = table_layout(main_width(1100.0));
        assert!(wide_status > narrow.width_of(Column::Status).unwrap());
        assert!(wide_tokens > narrow.width_of(Column::Tokens).unwrap());
        assert!((wide_status - 139.0).abs() < 1.0);
        assert!((wide_tokens - 166.0).abs() < 1.0);
    }

    #[test]
    fn narrow_table_drops_client_then_prompt_then_ret() {
        let narrow = table_layout(400.0);
        assert!(!narrow.has(Column::Client));
        assert!(!narrow.has(Column::Prompt));
        assert!(!narrow.has(Column::Ret));
        assert!(narrow.total_width() <= 400.01);
        let medium = table_layout(500.0);
        assert!(!medium.has(Column::Client));
        assert!(!medium.has(Column::Prompt));
        assert!(medium.has(Column::Ret));
    }
}
