use std::collections::BTreeMap;
use std::io::{self, Write};

use crate::{GateReport, Severity};

#[derive(Debug, Clone, Copy)]
pub struct OutputOptions {
    pub all: bool,
    pub summary: bool,
    pub japanese: bool,
    pub blind_spots: bool,
}

pub fn localized<'a>(japanese: bool, ja: &'a str, en: &'a str) -> &'a str {
    if japanese { ja } else { en }
}

pub fn localized_severity(severity: Severity, japanese: bool) -> &'static str {
    match (severity, japanese) {
        (Severity::Critical, true) => "致命的",
        (Severity::High, true) => "高",
        (Severity::Medium, true) => "中",
        (Severity::Low, true) => "低",
        (Severity::Critical, false) => "Critical",
        (Severity::High, false) => "High",
        (Severity::Medium, false) => "Medium",
        (Severity::Low, false) => "Low",
    }
}

pub fn localized_severity_by_name(severity: &str, japanese: bool) -> &str {
    if !japanese {
        return severity;
    }
    match severity {
        "Low" => "低",
        "Medium" => "中",
        "High" => "高",
        "Critical" => "致命的",
        _ => severity,
    }
}

/// English display names are also the stable keys in JSON reports.
pub type SeverityCounts = BTreeMap<&'static str, usize>;

pub fn severity_counts(severities: impl IntoIterator<Item = Severity>) -> SeverityCounts {
    let mut counts = SeverityCounts::new();
    for severity in severities {
        *counts
            .entry(localized_severity(severity, false))
            .or_default() += 1;
    }
    counts
}

pub fn write_summary(
    writer: &mut impl Write,
    severities: impl IntoIterator<Item = Severity>,
    japanese: bool,
) -> io::Result<()> {
    let counts = severity_counts(severities);
    let label = localized(japanese, "内訳", "Breakdown");
    writeln!(writer, "{label}: {}", format_summary(&counts, japanese))
}

fn format_summary(counts: &SeverityCounts, japanese: bool) -> String {
    if counts.is_empty() {
        return localized(japanese, "なし", "none").to_owned();
    }
    counts
        .iter()
        .map(|(severity, count)| {
            format!("{}={count}", localized_severity_by_name(severity, japanese))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn write_suppressed(writer: &mut impl Write, count: usize, japanese: bool) -> io::Result<()> {
    if count > 0 {
        let label = localized(japanese, "件の issue を抑制しました", "issues suppressed");
        writeln!(writer, "{count} {label}")?;
    }
    Ok(())
}

/// Detailed CLI output includes the threshold and count even on success.
pub fn write_gate(
    writer: &mut impl Write,
    gate: Option<&GateReport>,
    japanese: bool,
) -> io::Result<()> {
    let Some(gate) = gate else {
        return Ok(());
    };
    let status = if gate.passed { "PASS" } else { "FAIL" };
    let GateReport {
        fail_on, failing, ..
    } = gate;
    if japanese {
        writeln!(
            writer,
            "check: {status} (fail-on={fail_on}, threshold 以上の issue: {failing})"
        )
    } else {
        writeln!(
            writer,
            "check: {status} (fail-on={fail_on}, {failing} issue(s) at/above threshold)"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_keeps_english_key_order_in_both_languages() {
        let counts = severity_counts([Severity::Low, Severity::Critical, Severity::Low]);
        assert_eq!(format_summary(&counts, false), "Critical=1, Low=2");
        assert_eq!(format_summary(&counts, true), "致命的=1, 低=2");
        assert_eq!(format_summary(&severity_counts([]), true), "なし");
    }

    #[test]
    fn optional_lines_include_only_requested_details() -> io::Result<()> {
        let mut out = Vec::new();
        write_suppressed(&mut out, 0, false)?;
        write_gate(&mut out, None, true)?;
        assert!(out.is_empty());

        let gate = crate::gate_report(&[Severity::Critical], Severity::High, |s| *s);
        write_suppressed(&mut out, 2, true)?;
        write_gate(&mut out, Some(&gate), false)?;
        assert_eq!(
            out,
            "2 件の issue を抑制しました\ncheck: FAIL (fail-on=high, 1 issue(s) at/above threshold)\n".as_bytes()
        );
        Ok(())
    }
}
