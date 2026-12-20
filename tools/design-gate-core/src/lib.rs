pub mod baseline;
pub mod blind_spot;
pub mod cli;
pub mod gate;
pub mod issue;
pub mod output;
pub mod scoring;
pub mod suppress;
pub mod walker;

mod error;

pub use baseline::{
    BaselineWorktree, WorktreeGuard, prepare_baseline_worktree, relative_subpath, repo_root,
    run_git, run_git_with,
};
pub use blind_spot::{BlindSpot, BlindSpotManifest};
pub use cli::{USAGE_ERROR_EXIT, absorb_cargo_subcommand, select_mode, warn_ignored_modes};
pub use error::{CoreError, Result};
pub use gate::{GateReport, format_gate_line, gate_report};
pub use issue::{IssueKey, diff_issue_sets, sort_dedup_by_key, unique_by_key};
pub use output::{OutputOptions, localized, localized_severity, localized_severity_by_name};
pub use scoring::{Grade, Severity, grade_for_severities, grade_from_score};
pub use suppress::{SuppressionResult, apply_suppressions, is_suppressed};
pub use walker::{
    NoRustFiles, RustFileWalkerOptions, relative_path, relative_path_string, rust_files,
};

/// One-based line containing the start of a syntax range. Offsets are UTF-8 bytes.
pub fn line_for_range(source: &str, range: ra_ap_syntax::TextRange) -> usize {
    source
        .bytes()
        .take(usize::from(range.start()))
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}

#[cfg(test)]
mod tests {
    use ra_ap_syntax::TextRange;

    use super::line_for_range;

    #[test]
    fn reports_lines_from_byte_offsets_including_crlf_and_eof() {
        let source = "海\r\n空\n";
        for (offset, line) in [(0, 1), (1, 1), (4, 1), (5, 2), (9, 3), (20, 3)] {
            assert_eq!(
                line_for_range(source, TextRange::empty(offset.into())),
                line
            );
        }
    }
}
