//! Minimal `--name value` flags for the experiment binaries.

use std::str::FromStr;

#[derive(Debug, thiserror::Error)]
pub enum ArgError {
    #[error("--{name} needs a value")]
    MissingValue { name: String },
    #[error("--{name}: cannot parse {value:?}")]
    Invalid { name: String, value: String },
}

/// Value of `--name value` in the process arguments, or `default` when absent.
pub fn flag<T: FromStr>(name: &str, default: T) -> Result<T, ArgError> {
    flag_in(std::env::args().skip(1), name, default)
}

fn flag_in<T: FromStr>(
    args: impl IntoIterator<Item = String>,
    name: &str,
    default: T,
) -> Result<T, ArgError> {
    let wanted = format!("--{name}");
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg != wanted {
            continue;
        }
        let value = args.next().ok_or_else(|| ArgError::MissingValue {
            name: name.to_owned(),
        })?;
        return value.parse().map_err(|_| ArgError::Invalid {
            name: name.to_owned(),
            value,
        });
    }
    Ok(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_present_flag_and_falls_back_to_default() {
        let given = args(&["--samples", "50", "--host", "example.com"]);
        assert_eq!(flag_in(given.clone(), "samples", 10).expect("valid"), 50);
        assert_eq!(flag_in(given, "interval-ms", 1_000).expect("absent"), 1_000);
    }

    #[test]
    fn reports_missing_and_invalid_values() {
        let missing = flag_in::<u32>(args(&["--samples"]), "samples", 1);
        assert!(matches!(missing, Err(ArgError::MissingValue { .. })));
        let invalid = flag_in::<u32>(args(&["--samples", "many"]), "samples", 1);
        assert!(matches!(invalid, Err(ArgError::Invalid { .. })));
    }
}
