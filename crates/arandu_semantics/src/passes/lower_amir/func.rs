use super::{CalleeArgModes, LowerCtx, MoveState};
use crate::TypeCheckResult;
use crate::amir::{AmirFunc, AmirOperand, AmirTemp, AmirTerminator, TempId};
use crate::diagnostics::Diagnostic;
use crate::hir::{HirBlockId, HirExprId, HirFunc, HirProgram};
use crate::literal_pool::AmirLiteralPool;
use rustc_hash::{FxHashMap, FxHashSet};

type LoweredFunction = (
    AmirFunc,
    Vec<(TempId, crate::amir::LocalId)>,
    Vec<arandu_middle::Span>,
);

#[derive(Clone, Copy)]
pub(crate) enum BodyRoot {
    Block(HirBlockId),
    Expression(HirExprId),
    IsolatedBlock { block: HirBlockId, value_tail: bool },
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lower_func(
    f: &HirFunc,
    body: BodyRoot,
    tc: &TypeCheckResult,
    hir: &HirProgram,
    const_values: &FxHashMap<crate::SymbolId, crate::hir::HirExprId>,
    arg_modes: &CalleeArgModes,
    literal_pool: &mut AmirLiteralPool,
    func_diagnostics: &mut Vec<Diagnostic>,
    layout: arandu_middle::DataLayout,
    contract_mode: arandu_base::lang::ContractMode,
) -> Result<LoweredFunction, Diagnostic> {
    let mut ctx = LowerCtx {
        tc,
        hir,
        const_values,
        arg_modes,
        func_return_type: f.return_type,
        func_is_async: f.is_async,
        coroutine_depth: 0,
        locals: Vec::new(),
        temps: Vec::new(),
        builder: super::builder::AmirBuilder::new(),
        symbol_map: FxHashMap::default(),
        guard_borrows: FxHashMap::default(),
        loop_stack: Vec::new(),
        value_returns: Vec::new(),
        static_expansion_remaining: 200_000,
        static_expansion_product: 1,
        static_expansion_depth: 0,
        local_scopes: Vec::new(),
        borrowed_locals: rustc_hash::FxHashSet::default(),
        address_taken_symbols: rustc_hash::FxHashSet::default(),
        literal_pool,
        defer_frames: Vec::new(),
        temp_states: Vec::new(),
        temp_origins: Vec::new(),
        temp_place_origins: Vec::new(),
        debug_bindings: Vec::new(),
        local_states: Vec::new(),
        sealed_blocks: FxHashSet::default(),
        current_def: FxHashMap::default(),
        incomplete_phis: FxHashMap::default(),
        redirected_temps: FxHashMap::default(),
        current_span: arandu_middle::Span::new(0, 0, 0),
        layout,
        owned_string_temps: FxHashSet::default(),
        active_consts: Vec::new(),
        contract_mode,
        func_ensures: Vec::new(),
        contract_old_locals: FxHashMap::default(),
        contract_slices: Vec::new(),
    };

    // Return register is TempId(0) — span is the function header.
    let ret_ty = f.return_type;
    let ret_is_copy = tc.type_info.is_copy(ret_ty);
    let ret_is_nullable = false;
    ctx.temps.push(AmirTemp {
        id: TempId(0),
        ty: ret_ty,
        is_copy: ret_is_copy,
        is_nullable: ret_is_nullable,
        span: f.span,
    });
    ctx.temp_states.push(MoveState::Available);
    ctx.temp_origins.push(None);
    ctx.temp_place_origins.push(None);

    let mut params = Vec::new();
    let mut receiver = None;

    // Start with bb0 so we can emit parameter store instructions there.
    ctx.current_span = f.span;
    collect_address_taken_in_pool(&hir.pool, &mut ctx.address_taken_symbols);
    let bb0 = ctx.new_block();
    ctx.sealed_blocks.insert(bb0);
    ctx.builder.current_block = Some(bb0);

    for param in hir.pool.params_list(f.params) {
        let p_temp = ctx.with_span(param.span, |this| this.new_temp_id(param.ty));
        if param.is_receiver {
            receiver = Some(crate::amir::AmirReceiver {
                temp: p_temp,
                kind: param
                    .receiver_kind
                    .unwrap_or(crate::hir::ReceiverKind::Shared),
            });
        }
        params.push(p_temp);
        // Directly bind the parameter temp to the local variable in the entry block
        let p_local = ctx.new_local_id(param.ty, param.symbol, param.span);
        ctx.write_variable_source(p_local, AmirOperand::Copy(p_temp))?;
    }

    if contract_mode != arandu_base::lang::ContractMode::Ignore
        && matches!(body, BodyRoot::Block(_))
        && !f.contracts.is_empty()
    {
        for clause in &f.contracts {
            if clause.kind == arandu_base::lang::ContractKind::Requires {
                ctx.current_span = clause.span;
                let slice_block = ctx.builder.current_block;
                let start_idx = ctx.builder.stmts.len();
                let local_wm = ctx.locals.len();
                let temp_wm = ctx.temps.len();
                let cond = ctx.lower_expr(clause.expr, None, &tc.symbols)?;
                ctx.push_stmt(crate::amir::AmirStmt::Assert {
                    condition: cond,
                    trap: crate::amir::TrapKind::ContractViolation,
                });
                let end_idx = ctx.builder.stmts.len();
                if let Some(bb) = slice_block
                    && ctx.builder.current_block == Some(bb)
                {
                    ctx.contract_slices.push((
                        bb,
                        start_idx,
                        end_idx,
                        local_wm,
                        temp_wm,
                        clause.span,
                    ));
                }
            }
        }
        let ensures: Vec<_> = f
            .contracts
            .iter()
            .filter(|c| c.kind == arandu_base::lang::ContractKind::Ensures)
            .cloned()
            .collect();
        let mut old_exprs = Vec::new();
        for clause in &ensures {
            collect_contract_old_exprs(&hir.pool, clause.expr, &mut old_exprs);
        }
        for (old_id, inner_id) in old_exprs {
            if ctx.contract_old_locals.contains_key(&old_id) {
                continue;
            }
            let inner_expr = hir.pool.expr(inner_id);
            ctx.current_span = inner_expr.span;
            let val = ctx.lower_expr(inner_id, None, &tc.symbols)?;
            let old_local = ctx.new_compiler_local_id(inner_expr.ty, inner_expr.span);
            ctx.write_variable_source(old_local, val)?;
            ctx.contract_old_locals.insert(old_id, old_local);
        }
        ctx.func_ensures = ensures;
    }

    ctx.current_span = f.span;
    match body {
        BodyRoot::IsolatedBlock { block, value_tail } => {
            if value_tail {
                ctx.lower_block_as_expr(block, Some(TempId(0)), &tc.symbols)?;
            } else {
                ctx.lower_block(block, &tc.symbols)?;
            }
        }
        BodyRoot::Expression(expression) => {
            ctx.current_span = hir.pool.expr(expression).span;
            ctx.lower_expr(expression, Some(TempId(0)), &tc.symbols)?;
        }
        BodyRoot::Block(body) => {
            // SYN.1: only when the last statement is an expression (implicit return).
            // Empty bodies / last=`return`/`if`/… keep ordinary `lower_block` so we do
            // not invent a `Nil` store into a `void` return temp (breaks C backend).
            let returns_value = !matches!(
                tc.type_info.type_interner.resolve(ret_ty),
                crate::types::ArType::Void
            );
            let last_is_expr = {
                let stmts = hir.pool.stmt_list(hir.pool.block(body).statements);
                stmts
                    .last()
                    .is_some_and(|&sid| match hir.pool.stmt(sid).kind {
                        crate::hir::HirStmtKind::Expr(_) => returns_value,
                        // A trailing `match` is the value of a function that has one.
                        crate::hir::HirStmtKind::Match { .. } => returns_value && !f.is_async,
                        _ => false,
                    })
            };
            if last_is_expr {
                // Async bodies return bare `T` in source; wrap as `CoroutineReady` (A3).
                if f.is_async {
                    if let crate::types::ArType::Coroutine(payload_ty) =
                        tc.type_info.type_interner.resolve(ret_ty)
                    {
                        ctx.lower_block_as_expr_async_tail(body, payload_ty, &tc.symbols)?;
                    } else {
                        ctx.lower_block_as_expr(body, Some(TempId(0)), &tc.symbols)?;
                    }
                } else {
                    ctx.lower_block_as_expr(body, Some(TempId(0)), &tc.symbols)?;
                }
            } else {
                ctx.lower_block(body, &tc.symbols)?;
            }
        }
    }

    // If last block does not have a terminator, implicitly return
    if let Some(curr) = ctx.builder.current_block
        && ctx.builder.blocks[curr.as_usize()]
            .terminator
            .is_unreachable()
    {
        // Falling off a body without a tail value returns nothing, which
        // only a `void` function may do (Rust's E0308 for a missing tail).
        let returns_value = |ty: crate::types::TypeId| {
            !matches!(
                tc.type_info.type_interner.resolve(ty),
                crate::types::ArType::Void | crate::types::ArType::Error
            )
        };
        let declared = match tc.type_info.type_interner.resolve(ret_ty) {
            crate::types::ArType::Coroutine(payload) if f.is_async => payload,
            _ => ret_ty,
        };
        let falls_off_without_value = match body {
            BodyRoot::IsolatedBlock { value_tail, .. } => !value_tail,
            BodyRoot::Expression(_) => false,
            BodyRoot::Block(body) => {
                let stmts = hir.pool.stmt_list(hir.pool.block(body).statements);
                !stmts.last().is_some_and(|&sid| {
                    matches!(
                        hir.pool.stmt(sid).kind,
                        crate::hir::HirStmtKind::Expr(_) | crate::hir::HirStmtKind::Match { .. }
                    )
                })
            }
        };
        if falls_off_without_value && returns_value(declared) {
            let name = tc.symbols.get(f.symbol).name.clone();
            return Err(crate::Diagnostic::error(
                crate::DiagCode::T004IncompatibleReturnType,
                format!("function `{name}` can reach its end without returning a value"),
                f.span,
            )
            .with_label(f.span, "some path through this body has no `return`")
            .with_hint("return a value on every path, or end the body with an expression"));
        }
        ctx.emit_func_ensures(&tc.symbols)?;
        if let Some(curr) = ctx.builder.current_block {
            ctx.builder.blocks[curr.as_usize()].terminator = AmirTerminator::Return;
        }
    }

    // Seal all remaining unsealed blocks
    for i in 0..ctx.builder.blocks.len() {
        ctx.seal_block(crate::amir::BlockId::from_usize(i));
    }

    // OSSA Optimization passes
    // 1. Snapshot func for validation without cloning Vecs (take → check → put back).
    let raw_cfg = crate::cfg::compute_cfg_edges(&ctx.builder.blocks);
    let raw_block_params = ctx.builder.materialize_block_params();
    let mut raw_func = AmirFunc {
        symbol: f.symbol,
        return_type: ret_ty,
        receiver,
        params: params.clone(),
        locals: std::mem::take(&mut ctx.locals),
        temps: std::mem::take(&mut ctx.temps),
        blocks: std::mem::take(&mut ctx.builder.blocks),
        block_params: raw_block_params,
        stmts: std::mem::take(&mut ctx.builder.stmts),
        cfg: raw_cfg,
    };

    // 2. Run checks on raw func
    func_diagnostics.extend(crate::amir_validate::validate_amir_func(
        &raw_func,
        &tc.symbols,
        &tc.type_info.type_interner,
    ));
    func_diagnostics.extend(arandu_mir::definite_init::check_definite_init(
        &raw_func,
        &tc.symbols,
    ));
    func_diagnostics.extend(arandu_mir::move_checker::check_moves(
        &raw_func,
        &tc.symbols,
        &*tc.type_info,
    ));

    // Restore into ctx for phi elimination / rewrite.
    ctx.locals = std::mem::take(&mut raw_func.locals);
    ctx.temps = std::mem::take(&mut raw_func.temps);
    ctx.builder.blocks = std::mem::take(&mut raw_func.blocks);
    ctx.builder.stmts = std::mem::take(&mut raw_func.stmts);
    ctx.builder
        .restore_block_params_scratch(std::mem::take(&mut raw_func.block_params));
    drop(raw_func);

    // 3. OSSA Optimization passes
    ctx.eliminate_trivial_phis();
    ctx.prune_eliminated_parameters();
    ctx.rewrite_all_operands();

    let mut debug_bindings = std::mem::take(&mut ctx.debug_bindings)
        .into_iter()
        .filter_map(|(temp, local)| ctx.canonical_debug_temp(temp).map(|temp| (temp, local)))
        .collect::<Vec<_>>();
    debug_bindings.sort_unstable_by_key(|(temp, local)| (temp.as_usize(), local.as_usize()));
    debug_bindings.dedup();

    let cfg = crate::cfg::compute_cfg_edges(&ctx.builder.blocks);
    let amir_block_params = ctx.builder.materialize_block_params();
    let mut amir_f = AmirFunc {
        symbol: f.symbol,
        return_type: ret_ty,
        receiver,
        params,
        locals: ctx.locals,
        temps: ctx.temps,
        blocks: ctx.builder.blocks,
        block_params: amir_block_params,
        stmts: ctx.builder.stmts,
        cfg,
    };

    let mut debug_block_spans = std::mem::take(&mut ctx.builder.debug_block_spans);

    let callee_is_pure = |sym_id: crate::SymbolId| -> bool {
        if let Some(sym) = tc.symbols.try_get(sym_id)
            && sym.kind == crate::SymbolKind::ExternFunc
        {
            return false;
        }
        if let Some(&eff) = tc.type_info.function_effects.get(&sym_id)
            && (eff.0 & arandu_middle::EffectFlags::SIDE_EFFECTS_MASK) != 0
        {
            return false;
        }
        if let Some(&ty_id) = tc.type_info.decl_types.get(&sym_id)
            && let crate::types::ArType::Func(params_id, _) =
                tc.type_info.type_interner.resolve(ty_id)
        {
            for &p_id in tc.type_info.type_interner.type_args(params_id).iter() {
                if matches!(
                    tc.type_info.type_interner.resolve(p_id),
                    crate::types::ArType::RefMut(_)
                        | crate::types::ArType::MutSlice(_)
                        | crate::types::ArType::Ptr(_)
                ) {
                    return false;
                }
            }
        }
        true
    };

    if f.is_spec {
        func_diagnostics.extend(
            arandu_mir::contract_purity::check_contract_purity_diagnostics(
                &amir_f,
                &tc.symbols,
                &tc.type_info.type_interner,
                &callee_is_pure,
                f.span,
            ),
        );
    } else if !ctx.contract_slices.is_empty() {
        for &(bb, start, end, local_wm, temp_wm, span) in &ctx.contract_slices {
            let violations = arandu_mir::contract_purity::check_contract_slice_purity(
                &amir_f,
                &tc.symbols,
                &tc.type_info.type_interner,
                &callee_is_pure,
                &[(bb, start, end)],
                local_wm,
                temp_wm,
            );
            for v in violations {
                func_diagnostics.push(v.into_diagnostic(span));
            }
        }
    }

    // Lower Layer 0 contract Assert/Assume before dummy load/store pruning & drop elaboration.
    arandu_mir::contract_lower::lower_contracts_with_spans(
        &mut amir_f,
        &mut debug_block_spans,
        contract_mode,
    );

    // 4. Prune dummy loads and stores
    super::prune_dummy_loads_stores(&mut amir_f);

    // A3.4: rewrite Borrow→RelativeBorrow (LocalId index) for refs that cross Suspend;
    // *p becomes Load of the local so addresses never pin the state blob.
    arandu_mir::pin_free::apply_pin_free_refs(&mut amir_f, &tc.type_info.type_interner);

    // Drop obligations are part of the semantic AMIR inspected by M2. Inserting
    // them after borrow checking made O006 unreachable in the production
    // pipeline even though the checker itself implemented the rule.
    arandu_mir::drop_elaborate::elaborate_drops(&mut amir_f, &*tc.type_info, ctx.literal_pool);

    // A3.2: remaining absolute Ref/RefMut live into resume → O010.
    func_diagnostics.extend(arandu_mir::suspend_check::check_borrow_across_suspend(
        &amir_f,
        &tc.symbols,
        &tc.type_info.type_interner,
    ));

    promote_escaped_coroutines(&mut amir_f);

    Ok((amir_f, debug_bindings, debug_block_spans))
}

fn collect_contract_old_exprs(
    pool: &crate::hir::HirPool,
    expr_id: crate::hir::HirExprId,
    out: &mut Vec<(crate::hir::HirExprId, crate::hir::HirExprId)>,
) {
    use crate::hir::{HirCondition, HirExprKind, HirMatchArmBody, HirStringPart};
    match &pool.expr(expr_id).kind {
        HirExprKind::ContractOld(inner) => {
            out.push((expr_id, *inner));
        }
        HirExprKind::Generic { callee, .. } => collect_contract_old_exprs(pool, *callee, out),
        HirExprKind::Field { base, .. }
        | HirExprKind::SafeField { base, .. }
        | HirExprKind::Alloc { expr: base }
        | HirExprKind::Try { expr: base }
        | HirExprKind::Cast { expr: base, .. }
        | HirExprKind::Unary { expr: base, .. }
        | HirExprKind::ToStr { value: base }
        | HirExprKind::ResultCtor { value: base, .. }
        | HirExprKind::ArrayRepeat { value: base } => {
            collect_contract_old_exprs(pool, *base, out);
        }
        HirExprKind::Index { base, index }
        | HirExprKind::SafeIndex { base, index }
        | HirExprKind::NullCoalesce {
            left: base,
            right: index,
        }
        | HirExprKind::Binary {
            left: base,
            right: index,
            ..
        } => {
            collect_contract_old_exprs(pool, *base, out);
            collect_contract_old_exprs(pool, *index, out);
        }
        HirExprKind::Call { callee, args } => {
            collect_contract_old_exprs(pool, *callee, out);
            for &arg in pool.expr_list(*args) {
                collect_contract_old_exprs(pool, arg, out);
            }
        }
        HirExprKind::StructLiteral { fields, .. } => {
            for f in pool.field_inits_list(*fields) {
                collect_contract_old_exprs(pool, f.value, out);
            }
        }
        HirExprKind::Array { items } | HirExprKind::Tuple { items } => {
            for &item in pool.expr_list(*items) {
                collect_contract_old_exprs(pool, item, out);
            }
        }
        HirExprKind::If {
            condition,
            then_block,
            else_block,
        } => {
            let mut stack = vec![condition];
            while let Some(cond) = stack.pop() {
                match cond {
                    HirCondition::Expr(e) | HirCondition::Is { expr: e, .. } => {
                        collect_contract_old_exprs(pool, *e, out);
                    }
                    HirCondition::And(cs) => {
                        for c in cs.iter().rev() {
                            stack.push(c);
                        }
                    }
                }
            }
            for &sid in pool.stmt_list(pool.block(*then_block).statements) {
                if let crate::hir::HirStmtKind::Expr(e) = pool.stmt(sid).kind {
                    collect_contract_old_exprs(pool, e, out);
                }
            }
            for &sid in pool.stmt_list(pool.block(*else_block).statements) {
                if let crate::hir::HirStmtKind::Expr(e) = pool.stmt(sid).kind {
                    collect_contract_old_exprs(pool, e, out);
                }
            }
        }
        HirExprKind::Match { value, arms } => {
            collect_contract_old_exprs(pool, *value, out);
            for arm in pool.match_arms_list(*arms) {
                if let Some(g) = arm.guard {
                    collect_contract_old_exprs(pool, g, out);
                }
                match arm.body {
                    HirMatchArmBody::Expr(e) => collect_contract_old_exprs(pool, e, out),
                    HirMatchArmBody::Block(b) => {
                        for &sid in pool.stmt_list(pool.block(b).statements) {
                            if let crate::hir::HirStmtKind::Expr(e) = pool.stmt(sid).kind {
                                collect_contract_old_exprs(pool, e, out);
                            }
                        }
                    }
                }
            }
        }
        HirExprKind::StringInterp { parts } => {
            for part in parts {
                if let HirStringPart::Expr(e) = part {
                    collect_contract_old_exprs(pool, *e, out);
                }
            }
        }
        _ => {}
    }
}

fn promote_escaped_coroutines(func: &mut AmirFunc) {
    use crate::amir::{AmirRvalue, AmirStmt};
    let mut stack_coro_origins = FxHashMap::default();
    for block in &func.blocks {
        for instr_id in func.block_stmt_ids(block.id) {
            let stmt = &func.stmts.payloads[instr_id];
            if let AmirStmt::Assign {
                lhs,
                rhs: AmirRvalue::CoroutineReady { stack: true, .. },
            } = stmt
            {
                let lhs_val = TempId::from_usize(lhs.as_usize());
                stack_coro_origins.insert(lhs_val, instr_id);
            }
        }
    }

    if stack_coro_origins.is_empty() {
        return;
    }

    let mut temp_origins: FxHashMap<TempId, FxHashSet<TempId>> = FxHashMap::default();
    let mut local_origins: FxHashMap<crate::amir::LocalId, FxHashSet<TempId>> =
        FxHashMap::default();
    for t in stack_coro_origins.keys() {
        let t_val = TempId::from_usize(t.as_usize());
        let mut s = FxHashSet::default();
        s.insert(t_val);
        temp_origins.insert(t_val, s);
    }

    let mut escaped_origins = FxHashSet::default();

    let mut changed = true;
    while changed {
        changed = false;

        for block in &func.blocks {
            for instr_id in func.block_stmt_ids(block.id) {
                let stmt = &func.stmts.payloads[instr_id];
                match stmt {
                    AmirStmt::Assign { lhs, rhs } => {
                        let lhs_val = TempId::from_usize(lhs.as_usize());
                        let mut origins: FxHashSet<TempId> = FxHashSet::default();

                        match rhs {
                            AmirRvalue::Use(op)
                            | AmirRvalue::Discriminant { value: op }
                            | AmirRvalue::EnumPayload { value: op, .. }
                            | AmirRvalue::Len(op)
                            | AmirRvalue::Alloc(op)
                            | AmirRvalue::ToStr { value: op, .. }
                            | AmirRvalue::CoroutineReady { value: op, .. } => {
                                if let AmirOperand::Copy(src) | AmirOperand::Move(src) = op
                                    && let Some(src_origins) = temp_origins.get(src)
                                {
                                    origins.extend(src_origins);
                                }
                            }
                            AmirRvalue::Unary {
                                op: unary_op,
                                operand,
                            } => {
                                if !matches!(unary_op, crate::ops::UnaryOp::Await)
                                    && let AmirOperand::Copy(src) | AmirOperand::Move(src) = operand
                                    && let Some(src_origins) = temp_origins.get(src)
                                {
                                    origins.extend(src_origins);
                                }
                            }
                            AmirRvalue::Binary { left, right, .. } => {
                                if let AmirOperand::Copy(src) | AmirOperand::Move(src) = left
                                    && let Some(src_origins) = temp_origins.get(src)
                                {
                                    origins.extend(src_origins);
                                }
                                if let AmirOperand::Copy(src) | AmirOperand::Move(src) = right
                                    && let Some(src_origins) = temp_origins.get(src)
                                {
                                    origins.extend(src_origins);
                                }
                            }
                            AmirRvalue::FieldAccess {
                                base: AmirOperand::Copy(src) | AmirOperand::Move(src),
                                ..
                            } => {
                                if let Some(src_origins) = temp_origins.get(src) {
                                    origins.extend(src_origins);
                                }
                            }
                            AmirRvalue::StructLiteral { fields, .. } => {
                                for (_, op) in fields {
                                    if let AmirOperand::Copy(src) | AmirOperand::Move(src) = op
                                        && let Some(src_origins) = temp_origins.get(src)
                                    {
                                        origins.extend(src_origins);
                                    }
                                }
                            }
                            AmirRvalue::IndexAccess { base, index, .. } => {
                                if let AmirOperand::Copy(src) | AmirOperand::Move(src) = base
                                    && let Some(src_origins) = temp_origins.get(src)
                                {
                                    origins.extend(src_origins);
                                }
                                if let AmirOperand::Copy(src) | AmirOperand::Move(src) = index
                                    && let Some(src_origins) = temp_origins.get(src)
                                {
                                    origins.extend(src_origins);
                                }
                            }
                            AmirRvalue::Array { items } | AmirRvalue::Tuple { items } => {
                                for op in items {
                                    if let AmirOperand::Copy(src) | AmirOperand::Move(src) = op
                                        && let Some(src_origins) = temp_origins.get(src)
                                    {
                                        origins.extend(src_origins);
                                    }
                                }
                            }
                            AmirRvalue::EnumConstruct {
                                payload: Some(AmirOperand::Copy(src) | AmirOperand::Move(src)),
                                ..
                            } => {
                                if let Some(src_origins) = temp_origins.get(src) {
                                    origins.extend(src_origins);
                                }
                            }
                            AmirRvalue::Load(place) => {
                                if let Some(src_origins) = local_origins.get(&place.local) {
                                    origins.extend(src_origins);
                                }
                            }
                            _ => {}
                        }

                        if !origins.is_empty() {
                            let entry = temp_origins.entry(lhs_val).or_default();
                            let old_len = entry.len();
                            entry.extend(origins);
                            if entry.len() > old_len {
                                changed = true;
                            }
                        }
                    }
                    AmirStmt::Store {
                        lhs,
                        rhs: AmirOperand::Copy(src) | AmirOperand::Move(src),
                    } => {
                        if let Some(src_origins) = temp_origins.get(src) {
                            let entry = local_origins.entry(lhs.local).or_default();
                            let old_len = entry.len();
                            entry.extend(src_origins);
                            if entry.len() > old_len {
                                changed = true;
                            }

                            if !lhs.projections.is_empty() {
                                for &origin in src_origins {
                                    if escaped_origins.insert(origin) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    AmirStmt::Call { args, .. } => {
                        for arg in args {
                            if let AmirOperand::Copy(src) | AmirOperand::Move(src) = arg
                                && let Some(src_origins) = temp_origins.get(src)
                            {
                                for &origin in src_origins {
                                    if escaped_origins.insert(origin) {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            match &block.terminator {
                AmirTerminator::Return => {
                    if let Some(src_origins) = temp_origins.get(&TempId::from_usize(0)) {
                        for &origin in src_origins {
                            if escaped_origins.insert(origin) {
                                changed = true;
                            }
                        }
                    }
                }
                AmirTerminator::Goto { target, args } => {
                    let target_block = &func.blocks[target.as_usize()];
                    for (idx, arg) in args.iter().enumerate() {
                        if let AmirOperand::Copy(src) | AmirOperand::Move(src) = arg
                            && let Some(src_origins) = temp_origins.get(src).cloned()
                            && let Some(param) = func.block_params(target_block.params).get(idx)
                        {
                            let entry = temp_origins.entry(param.id).or_default();
                            let old_len = entry.len();
                            entry.extend(src_origins);
                            if entry.len() > old_len {
                                changed = true;
                            }
                        }
                    }
                }
                AmirTerminator::Branch {
                    condition: _,
                    if_true,
                    true_args,
                    if_false,
                    false_args,
                } => {
                    let true_block = &func.blocks[if_true.as_usize()];
                    for (idx, arg) in true_args.iter().enumerate() {
                        if let AmirOperand::Copy(src) | AmirOperand::Move(src) = arg
                            && let Some(src_origins) = temp_origins.get(src).cloned()
                            && let Some(param) = func.block_params(true_block.params).get(idx)
                        {
                            let entry = temp_origins.entry(param.id).or_default();
                            let old_len = entry.len();
                            entry.extend(src_origins);
                            if entry.len() > old_len {
                                changed = true;
                            }
                        }
                    }
                    let false_block = &func.blocks[if_false.as_usize()];
                    for (idx, arg) in false_args.iter().enumerate() {
                        if let AmirOperand::Copy(src) | AmirOperand::Move(src) = arg
                            && let Some(src_origins) = temp_origins.get(src).cloned()
                            && let Some(param) = func.block_params(false_block.params).get(idx)
                        {
                            let entry = temp_origins.entry(param.id).or_default();
                            let old_len = entry.len();
                            entry.extend(src_origins);
                            if entry.len() > old_len {
                                changed = true;
                            }
                        }
                    }
                }
                AmirTerminator::SwitchInt {
                    discriminant: _,
                    targets,
                    otherwise,
                } => {
                    for (_, target, args) in targets {
                        let target_block = &func.blocks[target.as_usize()];
                        for (idx, arg) in args.iter().enumerate() {
                            if let AmirOperand::Copy(src) | AmirOperand::Move(src) = arg
                                && let Some(src_origins) = temp_origins.get(src).cloned()
                                && let Some(param) = func.block_params(target_block.params).get(idx)
                            {
                                let entry = temp_origins.entry(param.id).or_default();
                                let old_len = entry.len();
                                entry.extend(src_origins);
                                if entry.len() > old_len {
                                    changed = true;
                                }
                            }
                        }
                    }
                    let other_block = &func.blocks[otherwise.0.as_usize()];
                    for (idx, arg) in otherwise.1.iter().enumerate() {
                        if let AmirOperand::Copy(src) | AmirOperand::Move(src) = arg
                            && let Some(src_origins) = temp_origins.get(src).cloned()
                            && let Some(param) = func.block_params(other_block.params).get(idx)
                        {
                            let entry = temp_origins.entry(param.id).or_default();
                            let old_len = entry.len();
                            entry.extend(src_origins);
                            if entry.len() > old_len {
                                changed = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    for origin in escaped_origins {
        if let Some(&instr_id) = stack_coro_origins.get(&origin)
            && let AmirStmt::Assign {
                rhs: AmirRvalue::CoroutineReady { stack, .. },
                ..
            } = &mut func.stmts.payloads[instr_id]
        {
            *stack = false;
        }
    }
}

// Extension helper to check if terminator is unreachable
trait TerminatorExt {
    fn is_unreachable(&self) -> bool;
}

impl TerminatorExt for AmirTerminator {
    fn is_unreachable(&self) -> bool {
        matches!(self, AmirTerminator::Unreachable)
    }
}

/// Pre-scans `pool.exprs` for local symbols whose address is taken via
/// `ref` / `mut ref` (including nested projections like `mut ref s.field`), so
/// `new_local_id` marks them `is_memory = true` before SSA construction.
fn collect_address_taken_in_pool(
    pool: &crate::hir::HirPool,
    out: &mut rustc_hash::FxHashSet<crate::SymbolId>,
) {
    for expr in pool.exprs.iter() {
        if let crate::hir::HirExprKind::Unary {
            op: arandu_middle::ops::UnaryOp::Ref | arandu_middle::ops::UnaryOp::RefMut,
            expr: inner,
        } = &expr.kind
            && let Some(sym) = root_symbol_of_expr(*inner, pool)
        {
            out.insert(sym);
        }
    }
}

fn root_symbol_of_expr(
    expr_id: crate::hir::HirExprId,
    pool: &crate::hir::HirPool,
) -> Option<crate::SymbolId> {
    let mut cur = expr_id;
    for _ in 0..16 {
        match &pool.expr(cur).kind {
            crate::hir::HirExprKind::Path { symbol } => return Some(*symbol),
            crate::hir::HirExprKind::Field { base, .. }
            | crate::hir::HirExprKind::SafeField { base, .. }
            | crate::hir::HirExprKind::Index { base, .. }
            | crate::hir::HirExprKind::SafeIndex { base, .. } => cur = *base,
            _ => return None,
        }
    }
    None
}
