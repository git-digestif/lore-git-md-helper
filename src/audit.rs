//! The factual audit: an auditor model compares an excerpt of a draft with
//! the evidence that the excerpt was written from.

use anyhow::{Context, Result};

use crate::ai_backend::Backend;
use crate::trace::trace_digest_attempt;

pub(crate) const MAX_ISSUES: usize = 8;

/// Audit `lines`, an excerpt of a draft with its line numbers, against
/// `evidence`, as the auditor `agent` instructs.  `what` names the kind of
/// digest in error messages.
pub(crate) async fn audit_section(
    agent: &str,
    what: &str,
    location: &str,
    evidence: &str,
    lines: &[(usize, &str)],
    backend: &Backend,
    trace_label: &str,
) -> Result<Vec<String>> {
    let numbered = lines
        .iter()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(line_number, line)| format!("L{line_number:04} {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let base = format!(
        "AUDIT LOCATION: {location}\n\nEVIDENCE:\n\n{evidence}\n---\n\n\
         DRAFT EXCERPT TO AUDIT -- ORIGINAL LINE IDS:\n\n{numbered}",
    );
    let label = format!("{trace_label}-audit-{location}");
    let mut correction = String::new();
    for attempt in 1..=2 {
        let prompt = format!("{base}{correction}");
        trace_digest_attempt(&label, attempt, "input.txt", &prompt)?;
        let verdict = backend
            .chat_audit(agent, &prompt, Some(0.0))
            .await
            .with_context(|| format!("{what} factual audit failed for {location}"))?;
        trace_digest_attempt(&label, attempt, "output.txt", &verdict)?;
        match parse_audit_verdict(&verdict, location, lines) {
            Ok(issues) => return Ok(issues),
            Err(err) if attempt == 1 => {
                eprintln!("[digestive] factual auditor response rejected: {err:#}");
                correction = format!(
                    "\n\nMANDATORY AUDIT FORMAT CORRECTION:\n\
                     The previous verdict was rejected: {err:#}\n\
                     Audit the same excerpt again. Use location {location} \
                     and copy one `LNNNN` citation ID from DRAFT EXCERPT TO \
                     AUDIT. Do not cite a source email or another topic.\n",
                );
            }
            Err(err) => return Err(err),
        }
    }
    unreachable!("the bounded audit loop always returns")
}

fn parse_audit_verdict(
    verdict: &str,
    location: &str,
    lines: &[(usize, &str)],
) -> Result<Vec<String>> {
    if verdict.trim() == "OK" {
        return Ok(Vec::new());
    }
    let mut issues = Vec::new();
    for line in verdict.lines().filter(|line| !line.trim().is_empty()) {
        let line = line.trim().trim_start_matches(['-', '*', ' ']).trim();
        let mut fields = line.splitn(3, "|||").map(str::trim);
        let topic = fields.next().unwrap_or_default();
        let citation = fields
            .next()
            .context("factual audit finding has no draft line citation")?;
        let issue = fields
            .next()
            .context("factual audit finding has no explanation")?;
        anyhow::ensure!(
            topic == location,
            "factual audit named {topic}, expected {location}"
        );
        anyhow::ensure!(
            !issue.is_empty(),
            "factual audit finding has an empty explanation"
        );
        let line_number = citation
            .strip_prefix('L')
            .context("factual audit citation does not start with `L`")?
            .parse::<usize>()
            .context("factual audit citation is not a line number")?;
        let (_, line) = lines
            .iter()
            .find(|(number, _)| *number == line_number)
            .with_context(|| {
                format!("factual auditor cited line `{citation}` outside {location}")
            })?;
        anyhow::ensure!(
            !line.trim().is_empty(),
            "factual auditor cited a blank draft line"
        );
        issues.push(format!("{topic}: line {line_number} `{line}` -- {issue}"));
    }
    if issues.is_empty() {
        anyhow::bail!("the factual auditor rejected the draft without naming an issue");
    }
    issues.truncate(MAX_ISSUES);
    Ok(issues)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_audit_verdict_accepts_only_a_bare_ok() {
        let lines = [
            (1, "### [T01] topic"),
            (2, ""),
            (3, "The series is ready to merge."),
        ];
        let parse = |verdict| parse_audit_verdict(verdict, "T01", &lines);
        assert!(parse("OK").unwrap().is_empty());
        assert!(parse("  OK\n").unwrap().is_empty());
        assert_eq!(
            parse("- T01 ||| L0003 ||| no delta states readiness").unwrap(),
            vec![
                "T01: line 3 `The series is ready to merge.` -- no delta states readiness"
                    .to_string()
            ],
        );
        assert!(
            parse("- T01 ||| L0099 ||| no delta states integration").is_err(),
            "an auditor may not invent the line it rejects",
        );
        for verdict in [
            "- T02 ||| L0003 ||| Wrong topic",
            "- T01 ||| L0002 ||| Blank line",
            "- T01 ||| L0000 ||| No such line",
            "- T01 ||| L0003 |||",
            "OK, with reservations",
        ] {
            assert!(parse(verdict).is_err(), "{verdict}");
        }

        let many: String = (1..=20)
            .map(|n| format!("- T01 ||| L0003 ||| unsupported claim {n}\n"))
            .collect();
        assert_eq!(parse(&many).unwrap().len(), MAX_ISSUES);
    }
}
