//! Deterministic simulator, reference model and checker.

pub mod clock;
pub mod disk;
pub mod queue;
pub mod rng;

/// Reading `crates/emberkv-sim/regressions.txt` (docs/sim.md section 7).
///
/// Each line has the form `<seed> <scenario> # <BUG-n or note>`. Blank lines and
/// lines starting with `#` are skipped.
pub mod regressions {
    use std::fmt;
    use std::path::{Path, PathBuf};

    /// One seed pinned in the regression file.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Regression {
        pub seed: u64,
        pub scenario: String,
        /// 1-based line number in the file, for error messages.
        pub line: usize,
    }

    /// Why the regression file could not be used.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum RegressionError {
        /// The file could not be read.
        Io(String),
        /// A line does not have the form `<seed> <scenario> # <note>`.
        BadLine { line: usize, text: String },
    }

    impl fmt::Display for RegressionError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                RegressionError::Io(msg) => write!(f, "cannot read regressions file: {msg}"),
                RegressionError::BadLine { line, text } => write!(
                    f,
                    "regressions.txt line {line}: expected `<seed> <scenario> # <note>`, got `{text}`"
                ),
            }
        }
    }

    /// Path of the regression file of this crate.
    pub fn default_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("regressions.txt")
    }

    /// Parse the contents of a regression file.
    pub fn parse(text: &str) -> Result<Vec<Regression>, RegressionError> {
        let mut out = Vec::new();
        for (idx, raw) in text.lines().enumerate() {
            let line = idx + 1;
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let bad = || RegressionError::BadLine {
                line,
                text: raw.to_string(),
            };
            let body = match trimmed.split_once('#') {
                Some((before, _note)) => before,
                None => trimmed,
            };
            let mut fields = body.split_whitespace();
            let seed = fields
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(bad)?;
            let scenario = fields.next().ok_or_else(bad)?;
            let valid_name = scenario
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
            if !valid_name || fields.next().is_some() {
                return Err(bad());
            }
            out.push(Regression {
                seed,
                scenario: scenario.to_string(),
                line,
            });
        }
        Ok(out)
    }

    /// Read and parse a regression file.
    pub fn load(path: &Path) -> Result<Vec<Regression>, RegressionError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| RegressionError::Io(format!("{}: {e}", path.display())))?;
        parse(&text)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn skips_blank_and_comment_lines() {
            let text = "# <seed> <scenario> # <BUG-n or note>\n\n   \n  # indented comment\n";
            assert_eq!(parse(text), Ok(vec![]));
        }

        #[test]
        fn reads_seed_scenario_and_note() {
            let text = "# header\n42 cache-ram # BUG-1\n7 durable-basic\n";
            let got = parse(text).unwrap();
            assert_eq!(
                got,
                vec![
                    Regression {
                        seed: 42,
                        scenario: "cache-ram".to_string(),
                        line: 2
                    },
                    Regression {
                        seed: 7,
                        scenario: "durable-basic".to_string(),
                        line: 3
                    },
                ]
            );
        }

        #[test]
        fn rejects_malformed_lines() {
            for bad in [
                "abc cache-ram # x",
                "42",
                "42 # only a note",
                "42 Cache-Ram # upper case",
                "42 cache-ram extra # x",
                "-1 cache-ram # negative",
            ] {
                assert!(
                    matches!(parse(bad), Err(RegressionError::BadLine { line: 1, .. })),
                    "accepted: {bad}"
                );
            }
        }

        #[test]
        fn shipped_file_parses() {
            assert!(load(&default_path()).is_ok());
        }
    }
}

// Keep the crate edges fixed by docs/architecture.md section 3 until real code uses them.
use emberkv_buf as _;
use emberkv_core as _;
use emberkv_hash as _;
use emberkv_proto as _;

pub mod checker;
pub mod harness;
pub mod model;
pub mod runner;
pub mod scenario;
pub mod toy;
pub mod workload;
