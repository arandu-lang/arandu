//! Unified agent-ready JSON envelope (`--machine`, schema `arandu.machine.v1`).
//!
//! Emits a single deterministic JSON object to stdout summarizing command
//! outcome, elapsed duration, target/artifact metadata, structured diagnostics
//! (with spans, labels, notes, and replacement hints), and optimization remarks.

use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use arandu_middle::remarks::{RemarkCollector, RemarkFilter};
use serde::Serialize;

use crate::cli_error::{CliFailure, CliResult};

pub const SCHEMA_VERSION: &str = "arandu.machine.v1";

static SESSION: Mutex<Option<MachineSession>> = Mutex::new(None);

#[derive(Debug)]
struct MachineSession {
    command: String,
    started_at: Instant,
    target: Option<String>,
    artifact: Option<ArtifactDto>,
    remarks_json: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
struct ArtifactDto {
    path: String,
    bytes: Option<u64>,
}

#[derive(Debug, Serialize)]
struct SpanDto {
    file_id: u32,
    start: u32,
    end: u32,
}

#[derive(Debug, Serialize)]
struct LabelDto {
    message: String,
    span: SpanDto,
}

#[derive(Debug, Serialize)]
struct ReplacementDto {
    span: SpanDto,
    new_text: String,
}

#[derive(Debug, Serialize)]
struct HintDto {
    message: String,
    replacement: Option<ReplacementDto>,
}

#[derive(Debug, Serialize)]
struct DiagnosticDto {
    code: String,
    severity: String,
    message: String,
    file: Option<String>,
    span: SpanDto,
    primary_label: Option<String>,
    labels: Vec<LabelDto>,
    notes: Vec<String>,
    hints: Vec<HintDto>,
}

#[derive(Debug, Serialize)]
struct ErrorDto {
    kind: &'static str,
    message: String,
}

#[derive(Debug, Serialize)]
struct MachineEnvelope {
    schema: &'static str,
    command: String,
    status: &'static str,
    exit_code: i32,
    duration_ms: u64,
    target: Option<String>,
    artifact: Option<ArtifactDto>,
    diagnostics: Vec<DiagnosticDto>,
    remarks: Vec<serde_json::Value>,
    error: Option<ErrorDto>,
}

/// Activates machine-mode capture for `command`.
pub fn begin(command: &str) {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(MachineSession {
        command: command.to_owned(),
        started_at: Instant::now(),
        target: None,
        artifact: None,
        remarks_json: Vec::new(),
    });
}

/// Returns true when `--machine` output mode is active for this invocation.
#[must_use]
pub fn is_active() -> bool {
    SESSION.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// Records the active compilation target triple or label.
#[allow(dead_code)]
pub fn record_target(target: impl Into<String>) {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = guard.as_mut() {
        session.target = Some(target.into());
    }
}

/// Records the emitted artifact path and its byte size when readable.
pub fn record_artifact(path: &Path) {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(session) = guard.as_mut() {
        let bytes = std::fs::metadata(path).map(|m| m.len()).ok();
        session.artifact = Some(ArtifactDto {
            path: path.display().to_string(),
            bytes,
        });
    }
}

/// Captures optimization remarks into the active JSON envelope.
pub fn record_remarks(collector: &RemarkCollector, filter: RemarkFilter) {
    let rendered = collector.render_json(filter);
    if rendered.trim().is_empty() {
        return;
    }
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    let Some(session) = guard.as_mut() else {
        return;
    };
    for line in rendered.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            session.remarks_json.push(value);
        }
    }
}

/// Builds the serialized envelope without mutating stdio (shared with tests).
fn build_envelope(session: MachineSession, result: &CliResult) -> MachineEnvelope {
    let duration_ms = u64::try_from(session.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (status, exit_code, diagnostics, error) = match result {
        Ok(success) => {
            let code = match success {
                crate::cli_error::CliSuccess::Done => 0,
                crate::cli_error::CliSuccess::ProgramExit(code) => *code,
            };
            let status = if code == 0 { "ok" } else { "error" };
            (status, code, Vec::new(), None)
        }
        Err(failure) => {
            let code = failure.exit_code();
            let (diags, err) = match failure {
                CliFailure::Usage { message } => (
                    Vec::new(),
                    Some(ErrorDto {
                        kind: "usage",
                        message: message.clone(),
                    }),
                ),
                CliFailure::Operational {
                    operation,
                    context,
                    source,
                } => (
                    Vec::new(),
                    Some(ErrorDto {
                        kind: "operational",
                        message: match context {
                            Some(path) => format!("{operation} {}: {source}", path.display()),
                            None => format!("{operation}: {source}"),
                        },
                    }),
                ),
                CliFailure::Diagnostics {
                    diagnostics,
                    source_path,
                    file_paths,
                } => {
                    let converted = diagnostics
                        .iter()
                        .map(|d| {
                            let file = file_paths
                                .get(&d.span.file_id)
                                .or(source_path.as_ref())
                                .map(|p| p.display().to_string());
                            DiagnosticDto {
                                code: d.code.as_str().to_owned(),
                                severity: format!("{:?}", d.severity).to_lowercase(),
                                message: d.message.clone(),
                                file,
                                span: SpanDto {
                                    file_id: d.span.file_id,
                                    start: d.span.start,
                                    end: d.span.end,
                                },
                                primary_label: d.primary_label.as_deref().cloned(),
                                labels: d
                                    .labels
                                    .iter()
                                    .map(|l| LabelDto {
                                        message: l.message.clone(),
                                        span: SpanDto {
                                            file_id: l.span.file_id,
                                            start: l.span.start,
                                            end: l.span.end,
                                        },
                                    })
                                    .collect(),
                                notes: d.notes.clone(),
                                hints: d
                                    .hints
                                    .iter()
                                    .map(|h| HintDto {
                                        message: h.message.clone(),
                                        replacement: h.replacement.as_ref().map(|r| {
                                            ReplacementDto {
                                                span: SpanDto {
                                                    file_id: r.span.file_id,
                                                    start: r.span.start,
                                                    end: r.span.end,
                                                },
                                                new_text: r.new_text.clone(),
                                            }
                                        }),
                                    })
                                    .collect(),
                            }
                        })
                        .collect();
                    (converted, None)
                }
            };
            ("error", code, diags, err)
        }
    };

    MachineEnvelope {
        schema: SCHEMA_VERSION,
        command: session.command,
        status,
        exit_code,
        duration_ms,
        target: session.target,
        artifact: session.artifact,
        diagnostics,
        remarks: session.remarks_json,
        error,
    }
}

/// If `--machine` mode is active, emits the single JSON envelope on stdout and
/// returns `true` so callers skip human-oriented rendering.
pub fn finish_and_emit(result: &CliResult) -> bool {
    let session = {
        let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    let Some(session) = session else {
        return false;
    };
    let envelope = build_envelope(session, result);
    if let Ok(json) = serde_json::to_string(&envelope) {
        println!("{json}");
    } else {
        println!(
            "{{\"schema\":\"{SCHEMA_VERSION}\",\"status\":\"error\",\"exit_code\":1,\"error\":{{\"kind\":\"internal\",\"message\":\"failed to serialize machine envelope\"}}}}"
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_error::CliSuccess;

    #[test]
    fn machine_envelope_serializes_ok_result() {
        let session = MachineSession {
            command: "check".to_owned(),
            started_at: Instant::now(),
            target: Some("host".to_owned()),
            artifact: None,
            remarks_json: Vec::new(),
        };
        let env = build_envelope(session, &Ok(CliSuccess::Done));
        let json: serde_json::Value = serde_json::to_value(env).expect("serialize envelope");
        assert_eq!(json["schema"], SCHEMA_VERSION);
        assert_eq!(json["command"], "check");
        assert_eq!(json["status"], "ok");
        assert_eq!(json["exit_code"], 0);
        assert_eq!(json["target"], "host");
        assert!(json["diagnostics"].as_array().is_some_and(Vec::is_empty));
    }

    #[test]
    fn machine_envelope_preserves_diagnostic_code_span_and_replacement_hint() {
        let session = MachineSession {
            command: "check".to_owned(),
            started_at: Instant::now(),
            target: None,
            artifact: None,
            remarks_json: Vec::new(),
        };
        let span = arandu_middle::Span::new(2, 10, 14);
        let diag = arandu_middle::Diagnostic::error(
            arandu_middle::DiagCode::T102TypedHole,
            "typed hole: expected 'int'",
            span,
        )
        .with_note("active effect constraints: @Effects(Pure)")
        .with_hint_replacement(arandu_middle::Hint {
            message: "fill with `x`".to_owned(),
            replacement: Some(arandu_middle::CodeReplacement {
                span,
                new_text: "x".to_owned(),
            }),
        });
        let failure = CliFailure::diagnostics(vec![diag], Some(std::path::PathBuf::from("a.aru")));
        let env = build_envelope(session, &Err(failure));
        let json: serde_json::Value = serde_json::to_value(env).expect("serialize envelope");
        assert_eq!(json["status"], "error");
        assert_eq!(json["exit_code"], 1);
        let d = &json["diagnostics"][0];
        assert_eq!(d["code"], "T102");
        assert_eq!(d["file"], "a.aru");
        assert_eq!(d["span"]["start"], 10);
        assert_eq!(d["span"]["end"], 14);
        assert_eq!(d["hints"][0]["replacement"]["new_text"], "x");
    }
}
