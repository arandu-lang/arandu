//! Diagnostic pipeline: computation on worker snapshots, staleness filtering
//! and publication to the client.
//!
//! Workers only analyze immutable snapshots; the main thread publishes results
//! and drops anything stale (dead document, old revision, unchanged
//! fingerprint, superseded version).

use crate::conv::span_to_range;
use crate::ide;
use crate::pool::{JobKey, Priority, WorkerPool};
use crate::state::ServerState;
use crate::uri_util::{parse_uri, uri_from_path};
use arandu_base::LineIndex;
use arandu_query::{AnalysisSnapshot, DocumentId, SourceFile};
use crossbeam_channel::Sender;
use lsp_server::{Connection, Message, Notification};
use lsp_types::notification::{Notification as _, PublishDiagnostics};
use lsp_types::{
    CodeDescription, Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, DiagnosticTag,
    Location, NumberOrString, PublishDiagnosticsParams, Uri,
};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Spawns one background diagnostics job for an already-committed document.
pub(crate) fn spawn_diagnostics(
    state: &ServerState,
    pool: &WorkerPool,
    job_tx: &Sender<crate::dispatcher::JobResult>,
    uri: Uri,
    doc_id: DocumentId,
) {
    // The latest client version advances before its debounced text reaches
    // Salsa. A workspace refresh must not label the old snapshot with it.
    if state.vfs.pending_text(uri.as_str()).is_some() {
        return;
    }
    let Some(doc) = state.docs.get(doc_id) else {
        return;
    };
    let source = doc.source;
    let version = state.version(doc_id);
    let snap = state.snapshot();
    let revision = snap.revision;
    let tx = job_tx.clone();
    let _ = pool.spawn(
        Priority::Background,
        Some(JobKey::Diagnostics(doc_id)),
        move |cancellation| {
            cancellation.link_query(snap.db.query_cancellation_token());
            if cancellation.is_cancelled() {
                return;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                arandu_query::catch_query_cancellation(|| compute_diagnostics(&snap, source))
            }));
            // Never hold a Salsa snapshot while the bounded result channel
            // waits for a writer that may itself be committing an edit.
            drop(snap);
            match outcome {
                Ok(Ok((diags, fingerprint))) => {
                    if cancellation.is_cancelled() {
                        return;
                    }
                    let _ = tx.send(crate::dispatcher::JobResult::Diagnostics {
                        uri,
                        doc_id,
                        version,
                        revision,
                        fingerprint,
                        diags,
                    });
                }
                Ok(Err(_)) => {}
                Err(payload) => {
                    crate::logging::log_panic("diagnostics", &payload);
                    let _ = tx.send(crate::dispatcher::JobResult::Failed { id: None, revision });
                }
            }
        },
    );
}

/// Spawns a background Layer-1 bounds-check verification job (`JobKey::Verification`)
/// for an already-committed document. Drops the Salsa snapshot before sending on
/// the bounded result channel so a writer commit can never deadlock.
pub(crate) fn spawn_verification(
    state: &ServerState,
    pool: &WorkerPool,
    job_tx: &Sender<crate::dispatcher::JobResult>,
    uri: Uri,
    doc_id: DocumentId,
) {
    if state.vfs.pending_text(uri.as_str()).is_some() {
        return;
    }
    let Some(doc) = state.docs.get(doc_id) else {
        return;
    };
    let source = doc.source;
    let snap = state.snapshot();
    let revision = snap.revision;
    let tx = job_tx.clone();
    let _ = pool.spawn(
        Priority::Background,
        Some(JobKey::Verification(doc_id)),
        move |cancellation| {
            cancellation.link_query(snap.db.query_cancellation_token());
            if cancellation.is_cancelled() {
                drop(snap);
                return;
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                arandu_query::catch_query_cancellation(|| {
                    arandu_query::verify_file_bounds_checks(&snap.db, source)
                })
            }));
            // Never hold a Salsa snapshot while blocking on the bounded result channel.
            drop(snap);
            if let Ok(Ok(proven_bounds_checks)) = outcome {
                if !cancellation.is_cancelled() {
                    let _ = tx.send(crate::dispatcher::JobResult::Verification {
                        doc_id,
                        revision,
                        proven_bounds_checks,
                    });
                }
            }
        },
    );
}

/// Re-runs diagnostics for every open document (after workspace events).
pub(crate) fn spawn_open_diagnostics(
    state: &ServerState,
    pool: &WorkerPool,
    job_tx: &Sender<crate::dispatcher::JobResult>,
) {
    use crate::uri_util::parse_uri as parse;
    let open: Vec<_> = state
        .open_uris
        .iter()
        .filter_map(|uri| {
            let parsed = parse(uri)?;
            let id = state.by_uri.get(uri).copied()?;
            Some((parsed, id))
        })
        .collect();
    for (uri, id) in open {
        spawn_diagnostics(state, pool, job_tx, uri, id);
    }
}

/// Fills newly available background capacity without replacing jobs that were
/// already admitted for the same documents.
pub(crate) fn refill_missing_diagnostics(
    state: &ServerState,
    pool: &WorkerPool,
    job_tx: &Sender<crate::dispatcher::JobResult>,
) {
    use crate::uri_util::parse_uri as parse;
    for (uri, id) in state.open_uris.iter().filter_map(|uri| {
        let parsed = parse(uri)?;
        let id = state.by_uri.get(uri).copied()?;
        Some((parsed, id))
    }) {
        if state
            .last_diag_fp
            .get(&id)
            .is_some_and(|(_, version, revision)| {
                *version == state.version(id) && *revision == state.revision()
            })
        {
            continue;
        }
        if !pool.contains_key(&JobKey::Diagnostics(id)) {
            spawn_diagnostics(state, pool, job_tx, uri, id);
        }
    }
}

pub(crate) fn compute_diagnostics(
    snap: &AnalysisSnapshot,
    source: SourceFile,
) -> (Vec<Diagnostic>, [u8; 32]) {
    let text = source.text(&snap.db);
    let mut line_indexes = HashMap::new();
    line_indexes.insert(*source.file_id(&snap.db), LineIndex::new(text));
    let source_uri = uri_from_path(source.path(&snap.db).as_ref());
    let ide_diags = arandu_query::file_ide_diagnostics(&snap.db, source);
    let fp = arandu_query::ide_diags_fingerprint(ide_diags);
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(fp.as_bytes());
    let diags = ide_diags
        .iter()
        .map(|d| {
            let span = arandu_base::Span::new(d.file_id, d.start, d.end);
            let primary_location =
                diagnostic_location(snap, span, &mut line_indexes).or_else(|| {
                    let index = line_indexes.get(&d.file_id)?;
                    source_uri.clone().map(|uri| Location {
                        uri,
                        range: span_to_range(index, span),
                    })
                });
            let range = primary_location
                .as_ref()
                .map_or_else(lsp_types::Range::default, |location| location.range);
            let severity = match d.severity {
                // A hole is the expected state of code being written: the
                // build refuses it, the editor informs (RFC 0036, H1).
                0 if d.code == "T102" => DiagnosticSeverity::INFORMATION,
                0 => DiagnosticSeverity::ERROR,
                1 => DiagnosticSeverity::WARNING,
                2 => DiagnosticSeverity::INFORMATION,
                _ => DiagnosticSeverity::HINT,
            };
            let related_information: Vec<_> = d
                .labels
                .iter()
                .filter_map(|label| {
                    diagnostic_location(
                        snap,
                        arandu_base::Span::new(label.file_id, label.start, label.end),
                        &mut line_indexes,
                    )
                    .map(|location| DiagnosticRelatedInformation {
                        location,
                        message: label.message.clone(),
                    })
                })
                .collect();
            let fixes = d
                .hints
                .iter()
                .filter_map(|hint| {
                    let replacement = hint.replacement.as_ref()?;
                    let location = diagnostic_location(
                        snap,
                        arandu_base::Span::new(
                            replacement.file_id,
                            replacement.start,
                            replacement.end,
                        ),
                        &mut line_indexes,
                    )?;
                    Some(ide::DiagnosticFixData {
                        title: hint.message.clone(),
                        uri: location.uri,
                        range: location.range,
                        new_text: replacement.new_text.clone(),
                    })
                })
                .collect();
            let data = ide::DiagnosticData {
                revision: snap.revision.as_u64(),
                primary_label: d.primary_label.as_deref().map(str::to_owned),
                notes: d.notes.clone(),
                hints: d.hints.iter().map(|hint| hint.message.clone()).collect(),
                fixes,
            };
            let mut message = d.message.clone();
            if let Some(primary_label) = d.primary_label.as_deref() {
                message.push_str("\n\n");
                message.push_str(primary_label);
            }
            for note in &d.notes {
                message.push_str("\n\nnote: ");
                message.push_str(note);
            }
            for hint in &d.hints {
                message.push_str("\n\nhint: ");
                message.push_str(&hint.message);
            }
            let code_description = (!d.code.starts_with("ICE"))
                .then(|| {
                    parse_uri(&format!(
                        "https://github.com/arandu-lang/arandu/blob/main/docs/errors/{}.md",
                        d.code
                    ))
                    .map(|href| CodeDescription { href })
                })
                .flatten();
            let tags = matches!(d.code.as_str(), "W001" | "W002" | "W003" | "W005" | "W007")
                .then(|| vec![DiagnosticTag::UNNECESSARY]);
            Diagnostic {
                range,
                severity: Some(severity),
                code: Some(NumberOrString::String(d.code.clone())),
                code_description,
                message,
                source: Some("arandu".into()),
                related_information: (!related_information.is_empty())
                    .then_some(related_information),
                tags,
                data: serde_json::to_value(data).ok(),
            }
        })
        .collect();
    (diags, bytes)
}

fn diagnostic_location(
    snap: &AnalysisSnapshot,
    span: arandu_base::Span,
    line_indexes: &mut HashMap<u32, LineIndex>,
) -> Option<Location> {
    let source = snap.db.source_file_by_id(span.file_id)?;
    let uri = uri_from_path(source.path(&snap.db).as_ref())?;
    let index = line_indexes
        .entry(span.file_id)
        .or_insert_with(|| LineIndex::new(source.text(&snap.db)));
    Some(Location {
        uri,
        range: span_to_range(index, span),
    })
}

pub(crate) fn publish_diagnostics(
    connection: &Connection,
    uri: Uri,
    diagnostics: Vec<Diagnostic>,
    version: Option<i32>,
) -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
    let params = PublishDiagnosticsParams {
        uri,
        diagnostics,
        version,
    };
    let not = Notification::new(
        PublishDiagnostics::METHOD.to_string(),
        serde_json::to_value(params)?,
    );
    connection.sender.send(Message::Notification(not))?;
    Ok(())
}
