//! The chart grammar for Proof Reports: the only charts a report can hold.
//!
//! A [`ChartSpec`] is one of a fixed set of kinds (the same union the
//! frontend draws, `src/types/proofReport.ts`), tagged by `kind`. Every spec
//! is checked by [`validate`] before a report is signed, so any stored report
//! can be drawn (and printed) without judgement calls. The rules follow the
//! app's chart design (DESIGN.md §7):
//!
//! 1. a title of 1 to 80 characters;
//! 2. donuts have at most 5 slices, none negative, and a total above zero;
//! 3. one value axis: a chart has one `unit`, series carry none of their own,
//!    and there is no field for a second axis;
//! 4. time axes are sorted oldest first with no repeated points;
//! 5. at most 5 series on a line or area chart (more: small multiples), at
//!    most 10 anywhere (the palette has 10 colours), at most 12 panels;
//! 6. bar charts over categories have at most 30 bars ("Other" for the rest);
//! 7. stacked bars and stacked areas hold no negative values;
//! 8. every row has the x field and every series (or panel) field, and
//!    values are numbers, text or null;
//! 9. waterfall totals equal the running sum of the steps before them;
//! 10. funnel stages never grow;
//! 11. heatmap cells are shares from 0 to 1, in a full rows × columns grid;
//! 12. comparisons give one value per period; ranks sit within 1..=of;
//!     table rows only use declared columns.
//!
//! There is no 3D, gradient or secondary axis: the types have no field for
//! them and unknown fields are refused when a spec is read.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

/// A data point: field name to number, text or null.
pub type Datum = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ValueFormat {
    Number,
    Compact,
    Percent,
    Currency,
    Duration,
    Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AxisType {
    /// `YYYY-MM-DD` days, or labels sortable as text (`2026-Q1`, `2026-07`).
    Time,
    Category,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Onchain,
    Backend,
    Computed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct XAxis {
    pub field: String,
    #[serde(rename = "type")]
    pub kind: AxisType,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SeriesRef {
    pub field: String,
    pub label: String,
}

/// Defines a chart struct with the fields every chart shares.
macro_rules! chart {
    ($(#[$m:meta])* $name:ident { $($(#[$fm:meta])* pub $f:ident : $t:ty,)* }) => {
        $(#[$m])*
        #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
        #[serde(deny_unknown_fields)]
        pub struct $name {
            pub title: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub description: Option<String>,
            /// The one unit of the chart's values (one axis).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub unit: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub format: Option<ValueFormat>,
            /// Shown under the chart: what was counted and from where.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub note: Option<String>,
            $($(#[$fm])* pub $f: $t,)*
        }
    };
}

chart!(
    /// Lines, areas and bars over time or categories.
    SeriesChart {
        pub x: XAxis,
        pub series: Vec<SeriesRef>,
        #[schema(value_type = Vec<Object>)]
        pub data: Vec<Datum>,
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Metric {
    pub label: String,
    pub values: Vec<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ValueFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_is_good: Option<bool>,
}

chart!(
    /// Each metric across periods, side by side.
    ComparisonChart {
        pub periods: Vec<String>,
        pub metrics: Vec<Metric>,
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    pub title: String,
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ValueFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

chart!(
    /// One small chart per metric, same x axis.
    SmallMultiplesChart {
        pub x: XAxis,
        pub panels: Vec<Panel>,
        #[schema(value_type = Vec<Object>)]
        pub data: Vec<Datum>,
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FunnelStep {
    pub label: String,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Origin>,
}

chart!(
    /// Ordered steps, e.g. sign-ups → wallet connected → first transaction.
    FunnelChart {
        pub steps: Vec<FunnelStep>,
    }
);

chart!(
    /// Cohorts (rows) by periods since start (columns); values are shares 0-1.
    HeatmapChart {
        pub rows: Vec<String>,
        pub columns: Vec<String>,
        pub values: Vec<Vec<Option<f64>>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub row_totals: Option<Vec<f64>>,
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RankItem {
    pub label: String,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highlight: Option<bool>,
}

chart!(
    /// Where the subject stands among its peers.
    RankChart {
        pub position: i64,
        pub of: i64,
        pub items: Vec<RankItem>,
    }
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepType {
    Total,
    Delta,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WaterfallStep {
    pub key: String,
    pub label: String,
    pub value: f64,
    #[serde(rename = "type")]
    pub kind: StepType,
}

chart!(
    /// From one total to another through additions and subtractions.
    WaterfallChart {
        pub steps: Vec<WaterfallStep>,
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Slice {
    pub label: String,
    pub value: f64,
}

chart!(
    DonutChart {
        pub slices: Vec<Slice>,
    }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub field: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numeric: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ValueFormat>,
}

chart!(
    TableChart {
        pub columns: Vec<Column>,
        #[schema(value_type = Vec<Object>)]
        pub rows: Vec<Datum>,
    }
);

/// One chart, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChartSpec {
    Line(SeriesChart),
    Area(SeriesChart),
    Bar(SeriesChart),
    StackedBar(SeriesChart),
    Comparison(ComparisonChart),
    SmallMultiples(SmallMultiplesChart),
    Funnel(FunnelChart),
    Heatmap(HeatmapChart),
    Rank(RankChart),
    Waterfall(WaterfallChart),
    Donut(DonutChart),
    Table(TableChart),
}

pub const MAX_TITLE: usize = 80;
pub const MAX_DONUT_SLICES: usize = 5;
pub const MAX_LINE_SERIES: usize = 5;
pub const MAX_SERIES: usize = 10;
pub const MAX_PANELS: usize = 12;
pub const MAX_BAR_CATEGORIES: usize = 30;
pub const MAX_TABLE_ROWS: usize = 500;

impl ChartSpec {
    pub fn title(&self) -> &str {
        match self {
            ChartSpec::Line(c) | ChartSpec::Area(c) | ChartSpec::Bar(c) | ChartSpec::StackedBar(c) => &c.title,
            ChartSpec::Comparison(c) => &c.title,
            ChartSpec::SmallMultiples(c) => &c.title,
            ChartSpec::Funnel(c) => &c.title,
            ChartSpec::Heatmap(c) => &c.title,
            ChartSpec::Rank(c) => &c.title,
            ChartSpec::Waterfall(c) => &c.title,
            ChartSpec::Donut(c) => &c.title,
            ChartSpec::Table(c) => &c.title,
        }
    }
}

fn key(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => format!("{:020.6}", n.as_f64().unwrap_or(0.0)),
        _ => String::new(),
    }
}

/// Rows have the x field and each value field; values are numbers, text or null.
fn check_rows(errs: &mut Vec<String>, x: &XAxis, fields: &[&str], data: &[Datum]) {
    for (i, row) in data.iter().enumerate() {
        if !row.contains_key(&x.field) {
            errs.push(format!("data[{i}]: missing x field \"{}\"", x.field));
        }
        for f in fields {
            match row.get(*f) {
                Some(Value::Number(_)) | Some(Value::Null) => {}
                Some(_) => errs.push(format!("data[{i}].{f}: must be a number or null")),
                None => errs.push(format!("data[{i}]: missing field \"{f}\"")),
            }
        }
    }
    if x.kind == AxisType::Time {
        let keys: Vec<String> = data.iter().map(|r| key(r.get(&x.field))).collect();
        if keys.windows(2).any(|w| w[0] > w[1]) {
            errs.push("time axis: points must be sorted oldest first".into());
        }
        let mut seen = std::collections::HashSet::new();
        if keys.iter().any(|k| !seen.insert(k.clone())) {
            errs.push("time axis: a time point appears twice".into());
        }
    }
}

/// Checks a spec against every rule; returns all the broken rules.
pub fn validate(c: &ChartSpec) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    let title = c.title().trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE {
        errs.push(format!("title: needs a title of 1 to {MAX_TITLE} characters"));
    }
    match c {
        ChartSpec::Line(s) | ChartSpec::Area(s) | ChartSpec::Bar(s) | ChartSpec::StackedBar(s) => {
            if s.series.is_empty() {
                errs.push("series: at least one series".into());
            }
            if s.series.len() > MAX_SERIES {
                errs.push(format!("series: at most {MAX_SERIES} series"));
            }
            if matches!(c, ChartSpec::Line(_) | ChartSpec::Area(_)) && s.series.len() > MAX_LINE_SERIES {
                errs.push(format!("series: at most {MAX_LINE_SERIES} lines on one chart; use small multiples"));
            }
            if matches!(c, ChartSpec::Bar(_) | ChartSpec::StackedBar(_)) && s.x.kind == AxisType::Category && s.data.len() > MAX_BAR_CATEGORIES {
                errs.push(format!("bars: at most {MAX_BAR_CATEGORIES} categories; show the top ones and \"Other\""));
            }
            let fields: Vec<&str> = s.series.iter().map(|r| r.field.as_str()).collect();
            check_rows(&mut errs, &s.x, &fields, &s.data);
            if matches!(c, ChartSpec::StackedBar(_))
                && s.data.iter().any(|r| fields.iter().any(|f| r.get(*f).and_then(Value::as_f64).is_some_and(|v| v < 0.0)))
            {
                errs.push("stacked: values can't be negative".into());
            }
        }
        ChartSpec::SmallMultiples(s) => {
            if s.panels.is_empty() || s.panels.len() > MAX_PANELS {
                errs.push(format!("panels: 1 to {MAX_PANELS} panels"));
            }
            let fields: Vec<&str> = s.panels.iter().map(|p| p.field.as_str()).collect();
            check_rows(&mut errs, &s.x, &fields, &s.data);
        }
        ChartSpec::Comparison(s) => {
            if s.periods.is_empty() || s.metrics.is_empty() {
                errs.push("comparison: needs periods and metrics".into());
            }
            for m in &s.metrics {
                if m.values.len() != s.periods.len() {
                    errs.push(format!("comparison: \"{}\" needs one value per period", m.label));
                }
            }
        }
        ChartSpec::Funnel(s) => {
            if s.steps.len() < 2 {
                errs.push("funnel: at least two stages".into());
            }
            if s.steps.windows(2).any(|w| w[1].value > w[0].value) {
                errs.push("funnel: a stage can't be larger than the one before".into());
            }
            if s.steps.iter().any(|st| st.value < 0.0) {
                errs.push("funnel: stages can't be negative".into());
            }
        }
        ChartSpec::Heatmap(s) => {
            if s.values.len() != s.rows.len() || s.values.iter().any(|r| r.len() != s.columns.len()) {
                errs.push("heatmap: values must be a rows × columns grid".into());
            }
            if s.values.iter().flatten().flatten().any(|v| !(0.0..=1.0).contains(v)) {
                errs.push("heatmap: cells are shares from 0 to 1".into());
            }
            if s.row_totals.as_ref().is_some_and(|t| t.len() != s.rows.len()) {
                errs.push("heatmap: one row total per row".into());
            }
            if s.rows.windows(2).any(|w| w[0] >= w[1]) {
                errs.push("time axis: cohorts must be sorted oldest first, once each".into());
            }
        }
        ChartSpec::Rank(s) => {
            if s.of < 1 || s.position < 1 || s.position > s.of {
                errs.push("rank: position must be within 1..=of".into());
            }
            if s.items.len() > MAX_BAR_CATEGORIES {
                errs.push(format!("rank: at most {MAX_BAR_CATEGORIES} items"));
            }
        }
        ChartSpec::Waterfall(s) => {
            if s.steps.first().map(|st| st.kind) != Some(StepType::Total) {
                errs.push("waterfall: starts with a total".into());
            }
            let mut running = 0.0;
            for (i, st) in s.steps.iter().enumerate() {
                match st.kind {
                    StepType::Total => {
                        if i > 0 && (st.value - running).abs() > 1e-6 * running.abs().max(1.0) {
                            errs.push(format!("waterfall: total \"{}\" is {} but the steps add up to {running}", st.label, st.value));
                        }
                        running = st.value;
                    }
                    StepType::Delta => running += st.value,
                }
            }
        }
        ChartSpec::Donut(s) => {
            if s.slices.len() > MAX_DONUT_SLICES {
                errs.push(format!("donut: at most {MAX_DONUT_SLICES} slices; group the rest as \"Other\" or use a bar chart"));
            }
            if s.slices.iter().any(|x| x.value < 0.0) {
                errs.push("donut: slices can't be negative".into());
            }
            if s.slices.iter().map(|x| x.value).sum::<f64>() <= 0.0 {
                errs.push("donut: the total must be above zero".into());
            }
        }
        ChartSpec::Table(s) => {
            if s.rows.len() > MAX_TABLE_ROWS {
                errs.push(format!("table: at most {MAX_TABLE_ROWS} rows"));
            }
            let known: std::collections::HashSet<&str> = s.columns.iter().map(|c| c.field.as_str()).collect();
            for (i, r) in s.rows.iter().enumerate() {
                if let Some(k) = r.keys().find(|k| !known.contains(k.as_str())) {
                    errs.push(format!("table: rows[{i}] has undeclared column \"{k}\""));
                }
                if r.values().any(|v| v.is_array() || v.is_object()) {
                    errs.push(format!("table: rows[{i}] values must be numbers, text or null"));
                }
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs)
    }
}

/// Reads a spec from JSON (refusing fields the grammar doesn't have, such
/// as a second axis or 3D) and validates it.
#[allow(dead_code)]
pub fn validate_json(v: &Value) -> Result<ChartSpec, Vec<String>> {
    let spec: ChartSpec = serde_json::from_value(v.clone()).map_err(|e| vec![format!("not a chart spec: {e}")])?;
    validate(&spec)?;
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line() -> Value {
        json!({ "kind": "line", "title": "Active accounts", "unit": "accounts",
                "x": { "field": "day", "type": "time" },
                "series": [{ "field": "v", "label": "Active" }],
                "data": [{ "day": "2026-07-01", "v": 1 }, { "day": "2026-07-02", "v": null }] })
    }

    fn broken(v: Value, needle: &str) -> bool {
        match validate_json(&v) {
            Ok(_) => false,
            Err(e) => e.iter().any(|m| m.contains(needle)),
        }
    }

    #[test]
    fn a_valid_line_passes_and_round_trips() {
        let c = validate_json(&line()).unwrap();
        assert_eq!(serde_json::to_value(&c).unwrap(), line());
    }

    #[test]
    fn rule_title() {
        let mut v = line();
        v["title"] = json!(" ");
        assert!(broken(v.clone(), "title"));
        v["title"] = json!("x".repeat(81));
        assert!(broken(v, "title"));
    }

    #[test]
    fn rule_donut_at_most_five_slices() {
        let slices = |n: usize, v: f64| (0..n).map(|i| json!({ "label": format!("s{i}"), "value": v })).collect::<Vec<_>>();
        let d = |s: Vec<Value>| json!({ "kind": "donut", "title": "Share", "slices": s });
        assert!(validate_json(&d(slices(5, 1.0))).is_ok());
        assert!(broken(d(slices(6, 1.0)), "at most 5 slices"));
        assert!(broken(d(vec![json!({"label":"a","value":-1}), json!({"label":"b","value":3})]), "negative"));
        assert!(broken(d(slices(2, 0.0)), "above zero"));
    }

    #[test]
    fn rule_no_dual_axes() {
        // No second axis field, and series carry no unit of their own.
        let mut v = line();
        v["y2"] = json!({ "field": "w" });
        assert!(broken(v, "not a chart spec"));
        let mut v = line();
        v["series"][0]["unit"] = json!("XLM");
        assert!(broken(v, "not a chart spec"));
    }

    #[test]
    fn rule_no_3d() {
        let mut v = line();
        v["kind"] = json!("pie3d");
        assert!(broken(v, "not a chart spec"));
        let mut v = line();
        v["depth"] = json!(20);
        assert!(broken(v, "not a chart spec"));
    }

    #[test]
    fn rule_time_axis_sorted() {
        let mut v = line();
        v["data"] = json!([{ "day": "2026-07-02", "v": 1 }, { "day": "2026-07-01", "v": 1 }]);
        assert!(broken(v.clone(), "sorted"));
        v["data"] = json!([{ "day": "2026-07-01", "v": 1 }, { "day": "2026-07-01", "v": 1 }]);
        assert!(broken(v, "appears twice"));
        let h = json!({ "kind": "heatmap", "title": "Retention", "rows": ["2026-07-06", "2026-06-29"], "columns": ["0"], "values": [[1.0], [1.0]] });
        assert!(broken(h, "cohorts must be sorted"));
    }

    #[test]
    fn rule_series_and_panel_limits() {
        let mut v = line();
        v["series"] = json!((0..6).map(|i| json!({ "field": "v", "label": format!("s{i}") })).collect::<Vec<_>>());
        assert!(broken(v.clone(), "small multiples"));
        v["kind"] = json!("bar");
        assert!(validate_json(&v).is_ok());
        v["series"] = json!((0..11).map(|i| json!({ "field": "v", "label": format!("s{i}") })).collect::<Vec<_>>());
        assert!(broken(v, "at most 10"));
        let sm = |n: usize| json!({ "kind": "small_multiples", "title": "Daily", "x": { "field": "day", "type": "time" },
            "panels": (0..n).map(|i| json!({ "title": format!("p{i}"), "field": "v" })).collect::<Vec<_>>(),
            "data": [{ "day": "2026-07-01", "v": 1 }] });
        assert!(validate_json(&sm(3)).is_ok());
        assert!(broken(sm(13), "panels"));
        assert!(broken(sm(0), "panels"));
    }

    #[test]
    fn rule_bar_categories() {
        let v = json!({ "kind": "bar", "title": "Top", "x": { "field": "k", "type": "category" },
            "series": [{ "field": "v", "label": "V" }],
            "data": (0..31).map(|i| json!({ "k": format!("c{i}"), "v": i })).collect::<Vec<_>>() });
        assert!(broken(v, "at most 30 categories"));
    }

    #[test]
    fn rule_stacked_non_negative() {
        let mut v = line();
        v["kind"] = json!("stacked_bar");
        v["data"][0]["v"] = json!(-2);
        assert!(broken(v, "stacked"));
    }

    #[test]
    fn rule_rows_complete_and_numeric() {
        let mut v = line();
        v["data"][0].as_object_mut().unwrap().remove("v");
        assert!(broken(v, "missing field"));
        let mut v = line();
        v["data"][0]["v"] = json!("12");
        assert!(broken(v, "number or null"));
        let mut v = line();
        v["data"][1].as_object_mut().unwrap().remove("day");
        assert!(broken(v, "missing x field"));
    }

    #[test]
    fn rule_waterfall_totals_add_up() {
        let w = |settled: f64| json!({ "kind": "waterfall", "title": "Recorded vs settled", "steps": [
            { "key": "recorded", "label": "Recorded", "value": 10, "type": "total" },
            { "key": "failed", "label": "Failed", "value": -2, "type": "delta" },
            { "key": "missing", "label": "Missing", "value": -1, "type": "delta" },
            { "key": "unrecorded", "label": "Unrecorded", "value": 3, "type": "delta" },
            { "key": "settled", "label": "Settled", "value": settled, "type": "total" } ] });
        assert!(validate_json(&w(10.0)).is_ok());
        assert!(broken(w(11.0), "add up"));
    }

    #[test]
    fn rule_funnel_never_grows() {
        let f = |b: f64| json!({ "kind": "funnel", "title": "Funnel", "steps": [
            { "label": "Signed up", "value": 10 }, { "label": "Wallet", "value": 6 }, { "label": "First tx", "value": b } ] });
        assert!(validate_json(&f(5.0)).is_ok());
        assert!(broken(f(7.0), "funnel"));
    }

    #[test]
    fn rule_heatmap_grid_and_shares() {
        let h = |vals: Value| json!({ "kind": "heatmap", "title": "Retention", "rows": ["2026-06-29", "2026-07-06"],
            "columns": ["Week 0", "Week 1"], "values": vals, "row_totals": [4, 2] });
        assert!(validate_json(&h(json!([[1.0, 0.5], [1.0, null]]))).is_ok());
        assert!(broken(h(json!([[1.0, 1.4], [1.0, null]])), "0 to 1"));
        assert!(broken(h(json!([[1.0], [1.0, null]])), "grid"));
    }

    #[test]
    fn rule_comparison_rank_table() {
        let c = json!({ "kind": "comparison", "title": "Quarters", "periods": ["2026-Q1", "2026-Q2"],
            "metrics": [{ "label": "Active", "values": [1, null] }] });
        assert!(validate_json(&c).is_ok());
        let mut bad = c.clone();
        bad["metrics"][0]["values"] = json!([1]);
        assert!(broken(bad, "one value per period"));
        let r = |p: i64| json!({ "kind": "rank", "title": "Rank", "position": p, "of": 10, "items": [] });
        assert!(validate_json(&r(3)).is_ok());
        assert!(broken(r(11), "rank"));
        assert!(broken(r(0), "rank"));
        let t = json!({ "kind": "table", "title": "Rows", "columns": [{ "field": "a", "label": "A" }], "rows": [{ "a": 1, "b": 2 }] });
        assert!(broken(t, "undeclared column"));
    }
}
