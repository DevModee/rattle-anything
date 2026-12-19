//! Independent behavior and verification statuses for human and JSON output.

use std::fmt;
use std::io::{self, Write};

use serde::{Deserialize, Serialize};

use crate::manifest::Checked;

/// Message for the fake toolchain or a simulated gate.
pub const SIMULATED: &str = "SIMULATED — nothing was proved";
/// Message for a prefix-only proof trial.
pub const TRIAL: &str = "TRIAL — no verdict";
/// Message for a real worker's build that skipped proof checking.
pub const UNPROVED: &str = "UNPROVED — no proof was attempted";
/// Message for a real proved build of a port with no accepted clause.
pub const BUILT: &str =
    "BUILT — proved safe (no undefined behavior); no accepted clause, so no contract was proved";
/// Scope of both the behavior checks and the proof verdict.
pub const NOT_PROVED: &str = "not proved: equivalence with the original";

/// Result of checking the original's recorded behavior against the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Behavior {
    /// The behavior checks passed.
    Pass,
    /// A behavior check failed.
    Fail,
}

impl fmt::Display for Behavior {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        })
    }
}

/// Status of verification for the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verification {
    /// The full proved harness built successfully on a real worker.
    Proved,
    /// Only a prefix of proof targets was tried.
    Trial,
    /// Verification ran through the fake toolchain.
    Simulated,
    /// A real worker ran an unproved build, as `compare` without `--proved`.
    Unproved,
    /// A real proved build succeeded, but the port has no accepted clause to prove.
    Built,
    /// A proved build was missing or failed.
    Failed,
}

impl Verification {
    fn notice(self) -> Option<&'static str> {
        match self {
            Self::Trial => Some(TRIAL),
            Self::Simulated => Some(SIMULATED),
            Self::Unproved => Some(UNPROVED),
            Self::Built => Some(BUILT),
            Self::Proved | Self::Failed => None,
        }
    }
}

impl fmt::Display for Verification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Proved => "proved",
            Self::Trial => "trial",
            Self::Simulated => "simulated",
            Self::Unproved => "unproved",
            Self::Built => "built",
            Self::Failed => "failed",
        })
    }
}

/// A report with separate behavior and verification statuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// Behavioral replay status.
    pub behavior: Behavior,
    /// Build verdict, established by the caller.
    pub verification: Verification,
    /// Checked-proof mode, when a real worker was used.
    pub checked: Option<Checked>,
}

impl Report {
    /// Creates a report with the two statuses.
    pub fn new(behavior: Behavior, verification: Verification) -> Self {
        Self {
            behavior,
            verification,
            checked: None,
        }
    }

    fn notices(&self) -> impl Iterator<Item = &'static str> {
        self.verification.notice().into_iter().chain([NOT_PROVED])
    }

    /// Writes a text report or a JSON object followed by a newline.
    pub fn write(&self, mut writer: impl Write, json: bool) -> io::Result<()> {
        if json {
            let mut output = serde_json::json!({
                "behavior": self.behavior,
                "verification": self.verification,
                "honesty": self.notices().collect::<Vec<_>>(),
            });
            if let Some(checked) = self.checked {
                output["checked"] = serde_json::json!(checked);
            }
            serde_json::to_writer(&mut writer, &output)?;
            writeln!(writer)
        } else {
            writeln!(writer, "{self}")
        }
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "behavior: {}", self.behavior)?;
        write!(f, "verification: {}", self.verification)?;
        if let Some(checked) = self.checked {
            write!(f, "\nchecked: {}", checked.as_str())?;
        }
        for notice in self.notices() {
            write!(f, "\n{notice}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honesty_constants_are_public_contracts() {
        assert_eq!(SIMULATED, "SIMULATED — nothing was proved");
        assert_eq!(TRIAL, "TRIAL — no verdict");
        assert_eq!(UNPROVED, "UNPROVED — no proof was attempted");
        assert_eq!(
            BUILT,
            "BUILT — proved safe (no undefined behavior); no accepted clause, so no contract was proved"
        );
        assert_eq!(NOT_PROVED, "not proved: equivalence with the original");
    }

    #[test]
    fn both_formats_report_each_status_and_required_notice() {
        for (behavior, behavior_text) in [(Behavior::Pass, "pass"), (Behavior::Fail, "fail")] {
            for (verification, verification_text, notice) in [
                (Verification::Proved, "proved", None),
                (Verification::Trial, "trial", Some(TRIAL)),
                (Verification::Simulated, "simulated", Some(SIMULATED)),
                (Verification::Unproved, "unproved", Some(UNPROVED)),
                (Verification::Built, "built", Some(BUILT)),
                (Verification::Failed, "failed", None),
            ] {
                let report = Report::new(behavior, verification);
                let notices = notice.into_iter().chain([NOT_PROVED]).collect::<Vec<_>>();

                let mut output = Vec::new();
                report.write(&mut output, false).unwrap();
                let output = String::from_utf8(output).unwrap();
                let mut lines = output.lines();
                assert_eq!(lines.next().unwrap(), format!("behavior: {behavior_text}"));
                assert_eq!(
                    lines.next().unwrap(),
                    format!("verification: {verification_text}")
                );
                assert_eq!(lines.collect::<Vec<_>>(), notices);

                let mut output = Vec::new();
                report.write(&mut output, true).unwrap();
                let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(
                    json,
                    serde_json::json!({
                        "behavior": behavior_text,
                        "verification": verification_text,
                        "honesty": notices,
                    })
                );
                assert_eq!(
                    serde_json::from_value::<Behavior>(json["behavior"].clone()).unwrap(),
                    behavior
                );
                assert_eq!(
                    serde_json::from_value::<Verification>(json["verification"].clone()).unwrap(),
                    verification
                );
            }
        }
    }

    #[test]
    fn checked_mode_is_reported_for_real_builds() {
        let mut report = Report::new(Behavior::Pass, Verification::Proved);
        report.checked = Some(Checked::Take);
        assert!(report.to_string().contains("\nchecked: take\n"));
        let mut output = Vec::new();
        report.write(&mut output, true).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(json["checked"], "take");
    }
}
