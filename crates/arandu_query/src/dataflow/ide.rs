use crate::db::HashEq;
use crate::{ArandCompilerDb, SourceFile};
use arandu_middle::amir::{AmirRvalue, AmirStmt, BlockId};
use arandu_middle::{DiagCode, Diagnostic, SymbolId};

#[cfg(any(test, debug_assertions))]
use super::ITEM_IDE_DIAGS_EXEC_COUNT;
use super::{
    analysis_amir, block_borrow_facts, block_dataflow_facts, file_signature_ide_diagnostics,
    item_attribute_diagnostics, item_flow_diagnostics, item_ide_diagnostics, memoized_source_unit,
    source_runtime_unit, IdeDiagnostic, IdeHint, IdeReplacement, ItemFlow,
};

pub(super) fn collect_item_ide_diagnostics(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> HashEq<Vec<IdeDiagnostic>> {
    #[cfg(any(test, debug_assertions))]
    ITEM_IDE_DIAGS_EXEC_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // A local typing holds the body diagnostics relative to its item.
    let typing = match crate::passes::item_local_typing(db, file, item_sym) {
        Some((local, at)) => local
            .diagnostics
            .iter()
            .map(|diagnostic| {
                let mut diagnostic = diagnostic.clone();
                crate::passes::for_each_span(&mut diagnostic, |span| *span = at.span(*span));
                diagnostic
            })
            .collect(),
        None => crate::ctfe::item_staged_typing(db, file, item_sym)
            .diagnostics
            .clone(),
    };
    let runtime = source_runtime_unit(db, item_sym);
    let runtime = runtime.as_deref();
    let mut out: Vec<IdeDiagnostic> = typing
        .iter()
        .map(|d| IdeDiagnostic::from_diag(d, Some(item_sym), None))
        .collect();
    out.extend(
        item_attribute_diagnostics(db, file, item_sym)
            .iter()
            .cloned(),
    );

    // Flow checks run on the memoized unit; only their positions are placed
    // here (RFC 0042), so a moved item does not check its body again.
    let flow = item_flow_diagnostics(db, file, item_sym);
    let at = if flow.local {
        crate::passes::item_local_typing(db, file, item_sym)
            .as_ref()
            .map(|(_, at)| at)
    } else {
        None
    };
    let mut item_start = None;
    for (index, diagnostic) in flow.diagnostics.iter().enumerate() {
        let mut diagnostic = diagnostic.clone();
        if let Some(at) = at {
            diagnostic.place(at);
        }
        if flow.fallback_fixes.contains(&(index as u32)) {
            let start = *item_start.get_or_insert_with(|| {
                crate::passes::item_source_input(db, file, item_sym).item_start
            });
            diagnostic.hints.push(fallback_fix(db, file, start));
        }
        out.push(diagnostic);
    }
    // Populate block facts only (do NOT call block_diagnostics — cycle risk).
    for bi in 0..analysis_amir(db, file, item_sym).blocks.len() {
        let bid = BlockId::from_usize(bi);
        let _ = block_dataflow_facts(db, file, item_sym, bid);
        let _ = block_borrow_facts(db, file, item_sym, bid);
    }

    if let Some(runtime) = runtime {
        let diagnostics = match &runtime.result {
            Ok(unit) => &unit.diagnostics,
            Err(errors) => errors,
        };
        for diagnostic in diagnostics {
            let mut converted = IdeDiagnostic::from_diag(diagnostic, Some(item_sym), None);
            if diagnostic.code == DiagCode::O004GenerationalFallback
                && diagnostic.severity == arandu_middle::Severity::Note
            {
                let start = *item_start.get_or_insert_with(|| {
                    crate::passes::item_source_input(db, file, item_sym).item_start
                });
                converted.hints.push(fallback_fix(db, file, start));
            }
            if !out.iter().any(|existing| {
                existing.start == converted.start
                    && existing.end == converted.end
                    && existing.code == converted.code
                    && existing.message == converted.message
            }) {
                out.push(converted);
            }
        }
    }

    if let Some(runtime) = runtime {
        for diagnostic in closure_diagnostics(db, file, item_sym, runtime) {
            let converted = IdeDiagnostic::from_diag(&diagnostic, Some(item_sym), None);
            if !out.contains(&converted) {
                out.push(converted);
            }
        }
        if let Ok(unit) = &runtime.result {
            enrich_hole_value_ranges(
                &mut out,
                &unit.function,
                &runtime.context.type_info.type_interner,
                &unit.literals,
            );
        } else if let Some(analysis_fn) = &runtime.analysis_function {
            let empty_pool = arandu_middle::literal_pool::AmirLiteralPool::default();
            enrich_hole_value_ranges(
                &mut out,
                analysis_fn,
                &runtime.context.type_info.type_interner,
                &empty_pool,
            );
        }
    }

    out.sort_by(|a, b| {
        (a.start, a.end, &a.code, &a.message).cmp(&(b.start, b.end, &b.code, &b.message))
    });
    out.dedup();
    HashEq::new(out)
}

/// Runs Layer-1 bounds-check witness verification across every function in
/// `file` and returns the total number of verified checks.
///
/// Called by the LSP's `JobKey::Verification` background job without adding
/// an `arandu_mir` dependency to `arandu_lsp`.
#[must_use]
pub fn verify_file_bounds_checks(db: &dyn ArandCompilerDb, file: SourceFile) -> usize {
    let mut proven = 0usize;
    for &item_sym in super::file_func_symbols(db, file).iter() {
        db.unwind_if_revision_cancelled();
        let Some(runtime) = source_runtime_unit(db, item_sym) else {
            continue;
        };
        let interner = &runtime.context.type_info.type_interner;
        let cert = if let Ok(unit) = &runtime.result {
            arandu_mir::bounds_check_elim::collect_verified_bounds_proofs(
                &unit.function,
                interner,
                &unit.literals,
            )
        } else if let Some(analysis_fn) = &runtime.analysis_function {
            let empty_pool = arandu_middle::literal_pool::AmirLiteralPool::default();
            arandu_mir::bounds_check_elim::collect_verified_bounds_proofs(
                analysis_fn,
                interner,
                &empty_pool,
            )
        } else {
            continue;
        };
        proven = proven.saturating_add(cert.proven_checks as usize);
    }
    proven
}

/// Enriches `T102` typed-hole diagnostics with bounded integer intervals
/// inferred by `arandu_mir::dataflow::ValueRangeInfo` without coupling
/// `arandu_typeck` to `arandu_mir`.
pub(crate) fn enrich_hole_value_ranges(
    out: &mut [IdeDiagnostic],
    func: &arandu_middle::amir::AmirFunc,
    interner: &arandu_middle::types::TypeInterner,
    literal_pool: &arandu_middle::literal_pool::AmirLiteralPool,
) {
    if !out.iter().any(|d| d.code == "T102") || func.blocks.is_empty() {
        return;
    }
    let mut analyses = arandu_mir::pass_manager::AnalysisManager::default();
    let rpo = analyses.rpo(func).to_vec();
    let vra = arandu_mir::dataflow::ValueRangeInfo::analyze(func, &rpo, interner, literal_pool);
    for diag in out.iter_mut() {
        if diag.code != "T102" {
            continue;
        }
        // Pick the block whose temp spans best contain or immediately precede the hole.
        let mut target_block = None;
        for block in &func.blocks {
            for stmt in func.block_stmts(block.id) {
                let lhs = match stmt {
                    AmirStmt::Assign { lhs, .. } | AmirStmt::Call { lhs: Some(lhs), .. } => {
                        Some(*lhs)
                    }
                    _ => None,
                };
                if let Some(tid) = lhs {
                    if let Some(temp) = func.temps.get(tid.as_usize()) {
                        if temp.span.start <= diag.start && temp.span.end >= diag.end {
                            target_block = Some(block.id);
                            break;
                        }
                    }
                }
            }
            if target_block.is_some() {
                break;
            }
        }
        let mut blocks_to_scan: Vec<BlockId> = match target_block {
            Some(bid) => vec![bid],
            None => rpo.clone(),
        };
        if target_block.is_some() {
            for &bid in &rpo {
                if !blocks_to_scan.contains(&bid) {
                    blocks_to_scan.push(bid);
                }
            }
        }
        let mut facts = Vec::new();
        for bid in blocks_to_scan {
            for temp in &func.temps {
                let tid = temp.id;
                if let arandu_mir::dataflow::RangeLattice::Range(range) =
                    vra.range_at_entry(bid, tid)
                {
                    if range.min > i64::MIN as i128 || range.max < i64::MAX as i128 {
                        let entry =
                            format!("t{} in [{}, {}]", tid.as_usize(), range.min, range.max);
                        if !facts.contains(&entry) {
                            facts.push(entry);
                            if facts.len() >= 4 {
                                break;
                            }
                        }
                    }
                }
            }
            if facts.len() >= 4 {
                break;
            }
        }
        if !facts.is_empty() {
            let note = format!("inferred value ranges: {}", facts.join(", "));
            if !diag.notes.contains(&note) {
                diag.notes.push(note);
            }
        }
    }
}

/// Diagnostics of the closure bodies `item` creates. A lambda's method and
/// code are synthesized functions with no item of their own; the build
/// checks them as units, and the editor reports the same at the lambda.
fn closure_diagnostics(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
    item: &crate::runtime::RuntimeUnit,
) -> Vec<Diagnostic> {
    let closures = &item.context.type_info.closures;
    if closures.is_empty() {
        return Vec::new();
    }
    // A unit typed with its file sees every closure of the file; the item's
    // are those written inside it.
    let own = if item.local {
        None
    } else {
        crate::passes::item_source_spans(db, file)
            .get(&item_sym)
            .copied()
    };
    let mut recipes: Vec<_> = closures
        .values()
        .filter(|recipe| {
            own.is_none_or(|own| {
                recipe.lambda_span.file_id == own.file_id
                    && own.start <= recipe.lambda_span.start
                    && recipe.lambda_span.end <= own.end
            })
        })
        .collect();
    recipes.sort_by_key(|recipe| (recipe.lambda_span.start, recipe.lambda_span.end));
    let mut diagnostics = Vec::new();
    for recipe in recipes {
        let code = recipe.owning.as_ref().map(|code| code.symbol);
        for symbol in std::iter::once(recipe.method_symbol).chain(code) {
            let key = item
                .instances
                .iter()
                .find(|(id, _)| *id == symbol)
                .map_or_else(
                    || arandu_middle::types::FunctionInstance {
                        definition: symbol,
                        arguments: Vec::new(),
                    },
                    |(_, key)| key.clone(),
                );
            let unit = crate::runtime::runtime_unit(
                db,
                crate::runtime::Instance::new(db, file, key.clone()),
            );
            let placed = crate::runtime::place_unit(db, &key, &unit.value);
            let unit = placed.as_ref().unwrap_or(&unit.value);
            diagnostics.extend(match &unit.result {
                Ok(function) => function.diagnostics.iter().cloned(),
                Err(errors) => errors.iter().cloned(),
            });
        }
    }
    diagnostics
}

pub(super) fn collect_file_ide_diagnostics(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
) -> HashEq<Vec<IdeDiagnostic>> {
    let program_res = crate::passes::parse(db, file);
    let signatures = crate::passes::declaration_signatures(db, file);

    let mut out: Vec<IdeDiagnostic> = Vec::new();
    let mut covered = std::collections::HashSet::new();

    if let Ok(program) = &**program_res {
        let items = arandu_typeck::body_item_symbols(program, signatures.resolved.as_ref());
        for &item_sym in &items {
            let diags = item_ide_diagnostics(db, file, item_sym);
            for d in diags.iter() {
                let key = (d.start, d.end, d.code.clone(), d.message.clone());
                if covered.insert(key) {
                    out.push(d.clone());
                }
            }
        }
    } else {
        // Parse failed: never show an empty Problems panel. Surface the full
        // recovering-parse diagnostics (lex + syntax) instead of nothing.
        let parse_diags = crate::passes::parse_diagnostics(db, file);
        for d in parse_diags.iter() {
            let diag = IdeDiagnostic::from_diag(d, None, None);
            let key = (
                diag.start,
                diag.end,
                diag.code.clone(),
                diag.message.clone(),
            );
            if covered.insert(key) {
                out.push(diag);
            }
        }
    }

    // Signature / resolve diags (imports, duplicate types, …).
    let sig_diags = file_signature_ide_diagnostics(db, file);
    for d in sig_diags.iter() {
        let key = (d.start, d.end, d.code.clone(), d.message.clone());
        if covered.insert(key) {
            out.push(d.clone());
        }
    }

    // Lowering accumulators include ownership diagnostics produced before an
    // invalid function can be published as AMIR, plus pre-promotion O004/O010
    // evidence. Preserve them at the file composition boundary; otherwise the
    // CLI rejects O002/O003/O006 while the IDE incorrectly reports a clean file.
    let _ = crate::passes::lower_amir(db, file);
    let lower_diags = crate::passes::lower_amir::accumulated::<
        arandu_middle::db::DiagnosticsAccumulator,
    >(db, file);
    let item_ranges = crate::passes::syntax_tree(db, file).item_ranges();
    for accumulated in lower_diags {
        if !matches!(
            accumulated.0.code,
            arandu_middle::DiagCode::O002MoveWhileBorrowed
                | arandu_middle::DiagCode::O003MutableBorrowConflict
                | arandu_middle::DiagCode::O004GenerationalFallback
                | arandu_middle::DiagCode::O006DestroyWhileBorrowed
                | arandu_middle::DiagCode::O010EscapeOfBorrowedValue
        ) {
            continue;
        }
        let mut diagnostic = IdeDiagnostic::from_diag(&accumulated.0, None, None);
        if accumulated.0.code == arandu_middle::DiagCode::O004GenerationalFallback
            && accumulated.0.severity == arandu_middle::Severity::Note
        {
            if let Some((start, _)) = item_ranges
                .iter()
                .copied()
                .find(|(start, end)| *start <= diagnostic.start && diagnostic.end <= *end)
            {
                diagnostic.hints.push(IdeHint {
                    message: "forbid this implicit fallback in the containing function".into(),
                    replacement: Some(IdeReplacement {
                        file_id: *file.file_id(db),
                        start,
                        end: start,
                        new_text: "@NoFallback\n".into(),
                    }),
                });
            }
        }
        let key = (
            diagnostic.start,
            diagnostic.end,
            diagnostic.code.clone(),
            diagnostic.message.clone(),
        );
        if covered.insert(key) {
            out.push(diagnostic);
        }
    }

    out.sort_by(|a, b| {
        (a.start, a.end, &a.code, &a.message).cmp(&(b.start, b.end, &b.code, &b.message))
    });
    HashEq::new(out)
}

fn fallback_fix(db: &dyn ArandCompilerDb, file: SourceFile, item_start: u32) -> IdeHint {
    IdeHint {
        message: "forbid this implicit fallback in the containing function".into(),
        replacement: Some(IdeReplacement {
            file_id: *file.file_id(db),
            start: item_start,
            end: item_start,
            new_text: "@NoFallback\n".into(),
        }),
    }
}

fn item_forbids_fallback(db: &dyn ArandCompilerDb, file: SourceFile, item_sym: SymbolId) -> bool {
    let prepared = crate::runtime::function_hir(db, file, item_sym);
    prepared.hir.as_ref().is_some_and(|hir| {
        hir.decls.iter().any(|&decl| {
            matches!(
                hir.pool.decl(decl),
                arandu_middle::hir::HirDecl::Func(function)
                    if function.symbol == item_sym && function.no_fallback
            )
        })
    })
}

/// Definite-init, move, borrow and escape checks of one source function, in
/// the coordinates of its memoized unit.
pub(super) fn collect_item_flow(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    item_sym: SymbolId,
) -> HashEq<ItemFlow> {
    let mut flow = ItemFlow::default();
    let amir = analysis_amir(db, file, item_sym);
    if amir.blocks.is_empty() {
        return HashEq::new(flow);
    }
    let runtime = memoized_source_unit(db, item_sym).map(|(_, unit)| unit);
    let runtime = runtime.as_deref();
    flow.local = runtime.is_some_and(|unit| unit.local);
    // Dense TypeIds are local to the producer. Never interpret this body
    // using the declaration interner or the aggregated module's context.
    let aggregate;
    let context = if let Some(unit) = runtime {
        &*unit.context
    } else {
        aggregate = crate::passes::lower_amir(db, file);
        &aggregate.type_check
    };
    let out = &mut flow.diagnostics;
    // `func_amir` is post-promotion, so the original borrow no longer
    // escapes when the ordinary escape checker runs. Preserve G5
    // observability from the explicit GenInsert semantic marker instead
    // of parsing presentation text or depending on a monolithic query.
    // Dormant for implicit promotion until R1: the pipeline no longer
    // promotes escapes (RFC 0001 amendment), so no GenInsert reaches here.
    for block in &amir.blocks {
        for stmt in amir.block_stmts(block.id) {
            let AmirStmt::Assign {
                rhs: AmirRvalue::GenInsert { origin, .. },
                ..
            } = stmt
            else {
                continue;
            };
            let diagnostic = Diagnostic::note(
                arandu_middle::DiagCode::O004GenerationalFallback,
                "generational fallback: compiler-managed owner promotion",
                *origin,
            )
            .with_label(*origin, "escape crosses the stack-only borrow boundary")
            .with_note(format!(
                "escape path: source borrow -> AMIR block {} -> GenRef storage",
                block.id.as_usize()
            ))
            .with_note("the promoted owner remains checked by generation at every access")
            .with_hint(
                "stack-first alternatives: shorten the borrow, pass the owner, return owned data, or use an explicit heap type",
            );
            flow.fallback_fixes.push(out.len() as u32);
            out.push(IdeDiagnostic::from_diag(
                &diagnostic,
                Some(item_sym),
                Some(block.id),
            ));
        }
    }
    for (bid, d) in
        arandu_mir::definite_init::check_definite_init_by_block(amir, context.symbols.as_ref())
    {
        out.push(IdeDiagnostic::from_diag(&d, Some(item_sym), Some(bid)));
    }
    for (bid, d) in arandu_mir::move_checker::check_moves_by_block(
        amir,
        context.symbols.as_ref(),
        &*context.type_info,
    ) {
        out.push(IdeDiagnostic::from_diag(&d, Some(item_sym), Some(bid)));
    }
    let data_layout = *db.target_config().data_layout(db);
    for (bid, d) in arandu_mir::copy_elision::check_large_implicit_copies_by_block(
        amir,
        context.symbols.as_ref(),
        &context.type_info.type_interner,
        &*context.type_info,
        data_layout,
        arandu_mir::copy_elision::DEFAULT_LARGE_COPY_THRESHOLD_BYTES,
    ) {
        out.push(IdeDiagnostic::from_diag(&d, Some(item_sym), Some(bid)));
    }
    for (bid, d) in arandu_mir::borrow_check::check_borrows_by_block_with_types(
        amir,
        context.symbols.as_ref(),
        &context.type_info.type_interner,
    ) {
        out.push(IdeDiagnostic::from_diag(&d, Some(item_sym), Some(bid)));
    }
    // Escape / O004: the tracked `--no-generational-fallback` Salsa input and the
    // function's own `@NoFallback`, read from the same HIR lowering uses.
    let no_fallback = *db.memory_policy_config().no_generational_fallback(db)
        || item_forbids_fallback(db, file, item_sym);
    for (bid, d) in arandu_mir::escape_analysis::check_escapes_by_block(
        amir,
        context.symbols.as_ref(),
        &context.type_info.type_interner,
        arandu_mir::escape_analysis::EscapeCheckOptions {
            no_fallback,
            // The per-item IDE pass must use the same exported contract as
            // full lowering. Dropping it here made a valid `ref` parameter
            // passthrough reappear as O004/O010 only in the editor.
            return_borrow: runtime
                .and_then(|unit| unit.borrow_summary.clone())
                .or_else(|| {
                    context
                        .type_info
                        .return_borrow_summaries
                        .get(&item_sym)
                        .cloned()
                }),
            data_layout,
        },
    ) {
        if d.code == DiagCode::O004GenerationalFallback
            && d.severity == arandu_middle::Severity::Note
            && !no_fallback
        {
            flow.fallback_fixes.push(out.len() as u32);
        }
        out.push(IdeDiagnostic::from_diag(&d, Some(item_sym), Some(bid)));
    }
    HashEq::new(flow)
}

#[cfg(test)]
mod tests {
    use super::enrich_hole_value_ranges;
    use crate::dataflow::IdeDiagnostic;
    use arandu_middle::amir::{
        AmirBasicBlock, AmirConstant, AmirFunc, AmirRvalue, AmirStmt, AmirStmtTable, AmirTemp,
        AmirTerminator, BlockId, TempId,
    };
    use arandu_middle::cfg::compute_cfg_edges;
    use arandu_middle::layout::DenseRange;
    use arandu_middle::literal_pool::AmirLiteralPool;
    use arandu_middle::types::{ArType, Primitive, TypeInterner};
    use arandu_middle::{Span, SymbolId};

    #[test]
    fn enrich_hole_value_ranges_attaches_bounded_intervals_only_to_t102() {
        let interner = TypeInterner::new();
        let i64_ty = interner.intern(ArType::Primitive(Primitive::I64));
        let mut pool = AmirLiteralPool::default();
        let seven = pool.intern_int("7");
        let mut stmts = AmirStmtTable::default();
        stmts.push(AmirStmt::Assign {
            lhs: TempId(0),
            rhs: AmirRvalue::Use(arandu_middle::amir::AmirOperand::Constant(
                AmirConstant::Pool(seven),
            )),
        });
        let blocks = vec![
            AmirBasicBlock {
                id: BlockId(0),
                params: DenseRange::empty(),
                statements: DenseRange::new(0, 1),
                terminator: AmirTerminator::Goto {
                    target: BlockId(1),
                    args: Vec::new(),
                },
            },
            AmirBasicBlock {
                id: BlockId(1),
                params: DenseRange::empty(),
                statements: DenseRange::empty(),
                terminator: AmirTerminator::Return,
            },
        ];
        let cfg = compute_cfg_edges(&blocks);
        let func = AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: i64_ty,
            receiver: None,
            params: Vec::new(),
            locals: Vec::new(),
            temps: vec![AmirTemp {
                id: TempId(0),
                ty: i64_ty,
                is_copy: true,
                is_nullable: false,
                span: Span::new(0, 0, 10),
            }],
            blocks,
            block_params: Vec::new(),
            stmts,
            cfg,
        };
        let mut diags = vec![
            IdeDiagnostic {
                code: "T102".into(),
                severity: 0,
                message: "typed hole: expected 'i64'".into(),
                start: 2,
                end: 6,
                primary_label: None,
                file_id: 0,
                func: None,
                block: None,
                labels: Vec::new(),
                notes: Vec::new(),
                hints: Vec::new(),
            },
            IdeDiagnostic {
                code: "T001".into(),
                severity: 0,
                message: "other".into(),
                start: 2,
                end: 6,
                primary_label: None,
                file_id: 0,
                func: None,
                block: None,
                labels: Vec::new(),
                notes: Vec::new(),
                hints: Vec::new(),
            },
        ];
        enrich_hole_value_ranges(&mut diags, &func, &interner, &pool);
        assert!(
            diags[0]
                .notes
                .iter()
                .any(|n| n.contains("inferred value ranges: t0 in [7, 7]")),
            "expected value range note on T102: {:?}",
            diags[0].notes
        );
        assert!(diags[1].notes.is_empty());
    }
}
