//! The chart grammar for Proof Reports: the only charts a report can hold.
//!
//! A [`ChartSpec`] names a chart kind from a fixed list, one x axis, one y
//! axis (there is no second y axis to ask for) and the rows to draw. Every
//! spec is checked by [`validate`] before a report is stored, so the
//! frontend (and the PDF made from it) can draw any stored report without
//! judgement calls. The rules follow the app's chart design (DESIGN.md §7):
//!
//! 1. a title, at most 80 characters;
//! 2. donuts have at most 5 slices, none negative, and a total above zero;
//! 3. one y axis: every series uses the y axis unit (no dual axes);
//! 4. time axes are sorted ascending with no repeated points;
//! 5. bars and columns start at zero;
//! 6. at most 5 series on a line or area chart (more: use small multiples),
//!    at most 10 anywhere (the palette has 10 colours);
//! 7. at most 30 categories on a bar chart (more: top N and "Other");
//! 8. stacked areas and stacked bars hold no negative values;
//! 9. every row has the x field and every series field, and values are
//!    numbers or null;
//! 10. waterfall totals equal the running sum of the steps before them;
//! 11. funnel stages never grow;
//! 12. heatmap cells are 0-100 percentages.
//!
//! There is no 3D, no gradient and no secondary axis: the types have no
//! field for them and unknown fields are refused when a spec is read.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChartKind {
    Line,
    Area,
    StackedArea,
    Column,
    Bar,
    StackedBar,
    Donut,
    Waterfall,
    Funnel,
    Heatmap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scale {
    /// `YYYY-MM-DD` days, or labels sortable as text (`2026-Q1`, `2026-07`).
    Time,
    Category,
    Linear,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Axis {
    /// The row field this axis reads.
    pub field: String,
    pub label: String,
    pub scale: Scale,
    /// Unit of the values on this axis, e.g. `accounts`, `%`, `XLM`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Lowest value shown (bars always start at 0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Series {
    /// The row field holding this series' values.
    pub field: String,
    pub name: String,
    /// Must equal the y axis unit (one axis, one unit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// One chart. Rows are plain objects: `x.field` and each series `field`
/// (and for heatmaps `y.field`) must be present in every row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChartSpec {
    pub kind: ChartKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    pub x: Axis,
    pub y: Axis,
    pub series: Vec<Series>,
    #[schema(value_type = Vec<Object>)]
    pub data: Vec<Map<String, Value>>,
    /// Waterfall only: the row field marking a step as `total` or `delta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_field: Option<String>,
}

pub const MAX_DONUT_SLICES: usize = 5;
pub const MAX_LINE_SERIES: usize = 5;
pub const MAX_SERIES: usize = 10;
pub const MAX_BAR_CATEGORIES: usize = 30;
pub const MAX_TITLE: usize = 80;

/// Checks a spec against every rule; returns all the broken rules.
pub fn validate(c: &ChartSpec) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    let title = c.title.trim();
    if title.is_empty() || title.chars().count() > MAX_TITLE {
        errs.push(format!("title: needs a title of 1 to {MAX_TITLE} characters"));
    }
    if c.series.is_empty() {
        errs.push("series: at least one series".into());
    }
    if c.series.len() > MAX_SERIES {
        errs.push(format!("series: at most {MAX_SERIES} series"));
    }
    if matches!(c.kind, ChartKind::Line | ChartKind::Area | ChartKind::StackedArea) && c.series.len() > MAX_LINE_SERIES {
        errs.push(format!("series: at most {MAX_LINE_SERIES} lines on one chart; use small multiples"));
    }
    // One axis: every series shares the y unit.
    for s in &c.series {
        if s.unit.is_some() && s.unit != c.y.unit {
            errs.push(format!("dual axis: series \"{}\" has unit {:?} but the y axis is {:?}", s.name, s.unit, c.y.unit));
        }
    }

    // Every row has the fields; values are numbers or null.
    let mut value_fields: Vec<&str> = c.series.iter().map(|s| s.field.as_str()).collect();
    if c.kind == ChartKind::Heatmap {
        value_fields.truncate(1);
    }
    for (i, row) in c.data.iter().enumerate() {
        if !row.contains_key(&c.x.field) {
            errs.push(format!("data[{i}]: missing x field \"{}\"", c.x.field));
        }
        if c.kind == ChartKind::Heatmap && !row.contains_key(&c.y.field) {
            errs.push(format!("data[{i}]: missing y field \"{}\"", c.y.field));
        }
        for f in &value_fields {
            match row.get(*f) {
                Some(Value::Number(_)) | Some(Value::Null) => {}
                Some(_) => errs.push(format!("data[{i}].{f}: must be a number or null")),
                None => errs.push(format!("data[{i}]: missing series field \"{f}\"")),
            }
        }
    }
    let num = |row: &Map<String, Value>, f: &str| row.get(f).and_then(Value::as_f64);

    // Time axes ascending, no repeats.
    if c.x.scale == Scale::Time {
        let keys: Vec<String> = c.data.iter().map(|r| key(r.get(&c.x.field))).collect();
        let mut seen = std::collections::HashSet::new();
        let multi_row = c.kind == ChartKind::Heatmap;
        if keys.windows(2).any(|w| w[0] > w[1]) {
            errs.push("time axis: points must be sorted oldest first".into());
        }
        if !multi_row && keys.iter().any(|k| !seen.insert(k.clone())) {
            errs.push("time axis: a time point appears twice".into());
        }
    }

    match c.kind {
        ChartKind::Donut => {
            if c.data.len() > MAX_DONUT_SLICES {
                errs.push(format!("donut: at most {MAX_DONUT_SLICES} slices; group the rest as \"Other\" or use a bar chart"));
            }
            if c.series.len() != 1 {
                errs.push("donut: exactly one series".into());
            }
            let f = value_fields.first().copied().unwrap_or("");
            if c.data.iter().any(|r| num(r, f).is_some_and(|v| v < 0.0)) {
                errs.push("donut: slices can't be negative".into());
            }
            if c.data.iter().filter_map(|r| num(r, f)).sum::<f64>() <= 0.0 {
                errs.push("donut: the total must be above zero".into());
            }
        }
        ChartKind::Bar | ChartKind::Column | ChartKind::StackedBar => {
            if c.y.min.is_some_and(|m| m != 0.0) {
                errs.push("bars: the value axis starts at zero".into());
            }
            if c.data.len() > MAX_BAR_CATEGORIES && c.x.scale != Scale::Time {
                errs.push(format!("bars: at most {MAX_BAR_CATEGORIES} categories; show the top ones and \"Other\""));
            }
        }
        ChartKind::Waterfall => {
            let Some(sf) = c.step_field.as_deref() else {
                errs.push("waterfall: needs step_field".into());
                return finish(errs);
            };
            let f = value_fields.first().copied().unwrap_or("");
            let mut running = 0.0;
            for (i, r) in c.data.iter().enumerate() {
                let v = num(r, f).unwrap_or(0.0);
                match r.get(sf).and_then(Value::as_str) {
                    Some("total") => {
                        if i > 0 && (v - running).abs() > 1e-6 * running.abs().max(1.0) {
                            errs.push(format!("waterfall: total at data[{i}] is {v} but the steps add up to {running}"));
                        }
                        running = v;
                    }
                    Some("delta") => running += v,
                    _ => errs.push(format!("waterfall: data[{i}].{sf} must be \"total\" or \"delta\"")),
                }
            }
        }
        ChartKind::Funnel => {
            let f = value_fields.first().copied().unwrap_or("");
            let vals: Vec<f64> = c.data.iter().filter_map(|r| num(r, f)).collect();
            if vals.windows(2).any(|w| w[1] > w[0]) {
                errs.push("funnel: a stage can't be larger than the one before".into());
            }
        }
        ChartKind::Heatmap => {
            let f = value_fields.first().copied().unwrap_or("");
            if c.data.iter().any(|r| num(r, f).is_some_and(|v| !(0.0..=100.0).contains(&v))) {
                errs.push("heatmap: cells are percentages from 0 to 100".into());
            }
        }
        _ => {}
    }
    if matches!(c.kind, ChartKind::StackedArea | ChartKind::StackedBar)
        && c.data.iter().any(|r| value_fields.iter().any(|f| num(r, f).is_some_and(|v| v < 0.0)))
    {
        errs.push("stacked: values can't be negative".into());
    }
    finish(errs)
}

fn finish(errs: Vec<String>) -> Result<(), Vec<String>> {
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs)
    }
}

fn key(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => format!("{:020.6}", n.as_f64().unwrap_or(0.0)),
        _ => String::new(),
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

    fn axis(field: &str, scale: Scale) -> Axis {
        Axis { field: field.into(), label: field.into(), scale, unit: None, min: None }
    }

    fn rows(v: Value) -> Vec<Map<String, Value>> {
        v.as_array().unwrap().iter().map(|r| r.as_object().unwrap().clone()).collect()
    }

    fn line() -> ChartSpec {
        ChartSpec {
            kind: ChartKind::Line,
            title: "Active accounts".into(),
            subtitle: None,
            x: axis("day", Scale::Time),
            y: axis("v", Scale::Linear),
            series: vec![Series { field: "v".into(), name: "Active".into(), unit: None }],
            data: rows(json!([{ "day": "2026-07-01", "v": 1 }, { "day": "2026-07-02", "v": null }])),
            step_field: None,
        }
    }

    fn broken(c: &ChartSpec, needle: &str) -> bool {
        validate(c).err().unwrap_or_default().iter().any(|e| e.contains(needle))
    }

    #[test]
    fn a_valid_line_passes() {
        assert_eq!(validate(&line()), Ok(()));
    }

    #[test]
    fn rule_title() {
        let mut c = line();
        c.title = " ".into();
        assert!(broken(&c, "title"));
        c.title = "x".repeat(81);
        assert!(broken(&c, "title"));
    }

    #[test]
    fn rule_donut_at_most_five_slices() {
        let mut c = line();
        c.kind = ChartKind::Donut;
        c.x = axis("k", Scale::Category);
        c.data = rows(json!([{"k":"a","v":1},{"k":"b","v":1},{"k":"c","v":1},{"k":"d","v":1},{"k":"e","v":1}]));
        assert_eq!(validate(&c), Ok(()));
        c.data.push(rows(json!([{"k":"f","v":1}])).remove(0));
        assert!(broken(&c, "at most 5 slices"));
        c.data = rows(json!([{"k":"a","v":-1},{"k":"b","v":3}]));
        assert!(broken(&c, "negative"));
        c.data = rows(json!([{"k":"a","v":0}]));
        assert!(broken(&c, "above zero"));
    }

    #[test]
    fn rule_no_dual_axes() {
        let mut c = line();
        c.y.unit = Some("accounts".into());
        c.series.push(Series { field: "v".into(), name: "Volume".into(), unit: Some("XLM".into()) });
        assert!(broken(&c, "dual axis"));
        // There is no field for a second axis at all.
        let mut j = serde_json::to_value(line()).unwrap();
        j["y2"] = json!({ "field": "w", "label": "w", "scale": "linear" });
        assert!(validate_json(&j).is_err());
    }

    #[test]
    fn rule_no_3d() {
        let mut j = serde_json::to_value(line()).unwrap();
        assert!(validate_json(&j).is_ok());
        j["kind"] = json!("pie3d");
        assert!(validate_json(&j).is_err());
        j["kind"] = json!("line");
        j["depth"] = json!(20);
        assert!(validate_json(&j).is_err());
    }

    #[test]
    fn rule_time_axis_sorted() {
        let mut c = line();
        c.data.reverse();
        assert!(broken(&c, "sorted"));
        let mut c = line();
        c.data[1].insert("day".into(), json!("2026-07-01"));
        assert!(broken(&c, "appears twice"));
    }

    #[test]
    fn rule_bars_start_at_zero() {
        let mut c = line();
        c.kind = ChartKind::Column;
        c.y.min = Some(50.0);
        assert!(broken(&c, "starts at zero"));
        c.y.min = Some(0.0);
        assert_eq!(validate(&c), Ok(()));
    }

    #[test]
    fn rule_series_limits() {
        let mut c = line();
        c.series = (0..6).map(|i| Series { field: "v".into(), name: format!("s{i}"), unit: None }).collect();
        assert!(broken(&c, "small multiples"));
        c.kind = ChartKind::Column;
        assert_eq!(validate(&c), Ok(()));
        c.series = (0..11).map(|i| Series { field: "v".into(), name: format!("s{i}"), unit: None }).collect();
        assert!(broken(&c, "at most 10"));
    }

    #[test]
    fn rule_bar_categories() {
        let mut c = line();
        c.kind = ChartKind::Bar;
        c.x = axis("k", Scale::Category);
        c.data = (0..31).map(|i| rows(json!([{ "k": format!("c{i}"), "v": i }])).remove(0)).collect();
        assert!(broken(&c, "at most 30 categories"));
    }

    #[test]
    fn rule_stacked_non_negative() {
        let mut c = line();
        c.kind = ChartKind::StackedArea;
        c.data[0].insert("v".into(), json!(-2));
        assert!(broken(&c, "stacked"));
    }

    #[test]
    fn rule_rows_complete_and_numeric() {
        let mut c = line();
        c.data[0].remove("v");
        assert!(broken(&c, "missing series field"));
        let mut c = line();
        c.data[0].insert("v".into(), json!("12"));
        assert!(broken(&c, "number or null"));
        let mut c = line();
        c.data[1].remove("day");
        assert!(broken(&c, "missing x field"));
    }

    #[test]
    fn rule_waterfall_totals_add_up() {
        let mut c = line();
        c.kind = ChartKind::Waterfall;
        c.x = axis("k", Scale::Category);
        c.step_field = Some("step".into());
        c.data = rows(json!([
            {"k":"Recorded","v":10,"step":"total"},
            {"k":"Failed","v":-2,"step":"delta"},
            {"k":"Missing","v":-1,"step":"delta"},
            {"k":"Unrecorded","v":3,"step":"delta"},
            {"k":"Settled","v":10,"step":"total"}
        ]));
        assert_eq!(validate(&c), Ok(()));
        c.data[4].insert("v".into(), json!(11));
        assert!(broken(&c, "add up"));
        c.step_field = None;
        assert!(broken(&c, "step_field"));
    }

    #[test]
    fn rule_funnel_never_grows() {
        let mut c = line();
        c.kind = ChartKind::Funnel;
        c.x = axis("k", Scale::Category);
        c.data = rows(json!([{"k":"Sign-ups","v":10},{"k":"Wallet","v":6},{"k":"First tx","v":7}]));
        assert!(broken(&c, "funnel"));
    }

    #[test]
    fn rule_heatmap_percentages() {
        let mut c = line();
        c.kind = ChartKind::Heatmap;
        c.x = axis("cohort", Scale::Time);
        c.y = axis("week", Scale::Category);
        c.data = rows(json!([{"cohort":"2026-07-01","week":0,"v":100},{"cohort":"2026-07-01","week":1,"v":40}]));
        assert_eq!(validate(&c), Ok(()));
        c.data[1].insert("v".into(), json!(140));
        assert!(broken(&c, "0 to 100"));
    }
}
