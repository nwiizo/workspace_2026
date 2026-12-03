//! Latency samples as a one-column CSV, `Latency_secs`, the format of the
//! book's ping script so the same file can be fed to either tool.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

const HEADER: &str = "Latency_secs";

#[derive(Debug, thiserror::Error)]
pub enum CsvError {
    #[error("failed to access {path}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path}:{line}: expected a non-negative number of seconds, got {value:?}")]
    Parse {
        path: PathBuf,
        line: usize,
        value: String,
    },
}

pub fn write_latency_csv(path: &Path, samples: &[Duration]) -> Result<(), CsvError> {
    let io_error = |source| CsvError::Io {
        path: path.to_path_buf(),
        source,
    };
    let mut out = io::BufWriter::new(fs::File::create(path).map_err(io_error)?);
    writeln!(out, "{HEADER}").map_err(io_error)?;
    for sample in samples {
        writeln!(out, "{}", sample.as_secs_f64()).map_err(io_error)?;
    }
    out.flush().map_err(io_error)
}

/// Reads samples, skipping the header and blank lines.
pub fn read_latency_csv(path: &Path) -> Result<Vec<Duration>, CsvError> {
    let text = fs::read_to_string(path).map_err(|source| CsvError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut samples = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let value = line.trim();
        if value.is_empty() || value == HEADER {
            continue;
        }
        let parse_error = || CsvError::Parse {
            path: path.to_path_buf(),
            line: index + 1,
            value: value.to_owned(),
        };
        let seconds: f64 = value.parse().map_err(|_| parse_error())?;
        samples.push(Duration::try_from_secs_f64(seconds).map_err(|_| parse_error())?);
    }
    Ok(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_samples_and_rejects_bad_rows() {
        let dir = std::env::temp_dir().join(format!("latency-measure-csv-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir is writable");
        let path = dir.join("samples.csv");
        let samples = vec![Duration::from_micros(1_500), Duration::from_millis(67)];
        write_latency_csv(&path, &samples).expect("write succeeds");
        assert_eq!(read_latency_csv(&path).expect("read succeeds"), samples);

        fs::write(&path, "Latency_secs\n0.1\n-1\n").expect("overwrite succeeds");
        let error = read_latency_csv(&path).expect_err("negative seconds are rejected");
        assert!(matches!(error, CsvError::Parse { line: 3, .. }), "{error}");
        fs::remove_dir_all(&dir).expect("cleanup succeeds");
    }
}
