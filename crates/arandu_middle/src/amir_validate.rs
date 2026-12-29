//! AMIR CFG invariant validation (CFG-1 … CFG-5 per `docs/arandu-amir-v0.1.md`).

use crate::SymbolTable;
use crate::amir::{
    AmirConstant, AmirFunc, AmirOperand, AmirProgram, AmirRvalue, AmirStmt, AmirTerminator,
    BlockId, reachable_blocks_dense,
};
use crate::diagnostics::{DiagCode, Diagnostic};
use crate::types::{ArType, Primitive, TypeId, TypeInterner};

/// Validate all functions in an AMIR program.
#[must_use]
pub fn validate_amir_program(
    program: &AmirProgram,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> Vec<Diagnostic> {
    program
        .funcs
        .iter()
        .flat_map(|f| validate_amir_func(f, symbols, interner))
        .collect()
}

#[must_use]
pub fn validate_amir_func(
    func: &AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> Vec<Diagnostic> {
    let span = symbols.get(func.symbol).span;
    let mut diags = Vec::new();

    if func.blocks.is_empty() {
        diags.push(Diagnostic::ice(
            DiagCode::ICEGEN002,
            "function has no basic blocks (CFG-4)".to_string(),
            span,
        ));
        return diags;
    }

    // Edges may target blocks later in the table. Validate every parameter
    // range before following any edge or slicing the dense pool. Malformed
    // IR must produce a reportable ICE, not panic inside the validator.
    for (i, block) in func.blocks.iter().enumerate() {
        let start = block.params.start_usize();
        let len = block.params.len_usize();
        if start > func.block_params.len() || len > func.block_params.len() - start {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "bb{i} parameter range (start={start}, len={len}) exceeds parameter pool length {} (IR-RANGE)",
                    func.block_params.len()
                ),
                span,
            ));
        }
    }
    if !diags.is_empty() {
        return diags;
    }

    for (i, block) in func.blocks.iter().enumerate() {
        if block.id.as_usize() != i {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "block at index {i} has mismatched BlockId bb{} (expected bb{i}) (CFG-0)",
                    block.id.as_usize()
                ),
                span,
            ));
        }
        if !is_valid_terminator(&block.terminator) {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!("bb{i}: invalid terminator (CFG-1)"),
                span,
            ));
        }

        for succ in terminator_targets(&block.terminator) {
            if succ.as_usize() >= func.blocks.len() {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "bb{i}: terminator targets non-existent bb{} (CFG-3)",
                        succ.as_usize()
                    ),
                    span,
                ));
            }
        }

        for_each_terminator_edge(&block.terminator, |target, args| {
            let Some(target_block) = func.blocks.get(target.as_usize()) else {
                return;
            };
            let target_params = func.block_params(target_block.params);
            let arg_count = args.len();
            if arg_count != target_params.len() {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "bb{i} passes {arg_count} argument(s) to bb{}, which expects {} block parameter(s) (SSA-EDGE)",
                        target.as_usize(),
                        target_params.len()
                    ),
                    span,
                ));
            }
            for (arg_index, (arg, param)) in args.iter().zip(target_params).enumerate() {
                let Some(arg_ty) = operand_type(func, arg, interner) else {
                    continue;
                };
                if !edge_types_compatible(interner, arg_ty, param.ty) {
                    diags.push(Diagnostic::ice(
                        DiagCode::ICEGEN002,
                        format!(
                            "in func '{}': bb{i} argument {arg_index} to bb{} has type {}, but block parameter expects {} (SSA-TYPE)",
                            symbols.get(func.symbol).name,
                            target.as_usize(),
                            type_name(interner, arg_ty),
                            type_name(interner, param.ty)
                        ),
                        span,
                    ));
                }
            }
        });
    }

    let mut stmt_owner = vec![None; func.stmts.len()];
    for (i, block) in func.blocks.iter().enumerate() {
        let range = block.statements;
        if range.end_usize() > func.stmts.len() {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "bb{i} statement range {}..{} exceeds statement table length {} (IR-RANGE)",
                    range.start_usize(),
                    range.end_usize(),
                    func.stmts.len()
                ),
                span,
            ));
            continue;
        }
        for stmt_index in range.as_range() {
            if let Some(previous_block) = stmt_owner[stmt_index].replace(i) {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "statement {stmt_index} is owned by both bb{previous_block} and bb{i} (IR-RANGE)"
                    ),
                    span,
                ));
            }
        }
    }

    let reachable = reachable_blocks_dense(func);
    for (i, block) in func.blocks.iter().enumerate() {
        if i == 0 {
            continue;
        }
        // A check proved to pass leaves its trap block behind, harmless.
        if !reachable.contains(BlockId::from_usize(i))
            && !matches!(
                block.terminator,
                AmirTerminator::Unreachable | AmirTerminator::Trap(_)
            )
        {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!("bb{i}: not reachable from bb0 (CFG-5)"),
                span,
            ));
        }
    }

    for (i, local) in func.locals.iter().enumerate() {
        if local.id.as_usize() != i {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "local at index {i} has mismatched LocalId s{} (expected s{i}) (TYP-2)",
                    local.id.as_usize()
                ),
                span,
            ));
        }
        if interner.is_error(local.ty) {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "local s{} has poison type Error (TYP-1)",
                    local.id.as_usize()
                ),
                span,
            ));
        }
    }

    for (i, temp) in func.temps.iter().enumerate() {
        if temp.id.as_usize() != i {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "temp at index {i} has mismatched TempId _{} (expected _{i}) (TYP-2)",
                    temp.id.as_usize()
                ),
                span,
            ));
        }
        if interner.is_error(temp.ty) {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "in func '{}': temp _{} has poison type Error (TYP-1)",
                    symbols.get(func.symbol).name,
                    temp.id.as_usize()
                ),
                span,
            ));
        }
    }

    for (block_index, block) in func.blocks.iter().enumerate() {
        for (param_index, param) in func.block_params(block.params).iter().enumerate() {
            let Some(temp) = func.temps.get(param.id.as_usize()) else {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "bb{block_index} parameter {param_index} references missing temp _{} (SSA-PARAM)",
                        param.id.as_usize()
                    ),
                    span,
                ));
                continue;
            };
            if temp.ty != param.ty {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "bb{block_index} parameter {param_index} type {} disagrees with temp _{} type {} (SSA-PARAM)",
                        type_name(interner, param.ty),
                        param.id.as_usize(),
                        type_name(interner, temp.ty)
                    ),
                    span,
                ));
            }
        }
    }

    validate_gen_operations(func, interner, &mut diags);
    validate_vector_operations(func, interner, span, &mut diags);
    validate_scalar_selects(func, interner, span, &mut diags);
    validate_non_copy_projections(func, span, &mut diags);
    validate_memory_local_invariants(func, &reachable, span, &mut diags);
    validate_no_raw_aggregate_equality(func, &reachable, interner, span, &mut diags);
    validate_linear_temp_moves(func, &reachable, interner, span, &mut diags);
    validate_defined_temps(func, &reachable, span, &mut diags);

    diags
}

/// RFC 0045 Phase 3 (`OSSA-MEM`):
/// 1. Any local accessed via `Borrow`/`BorrowMut`, projected `Load`, or projected
///    `Store` in a reachable block must have `is_memory == true`, otherwise
///    `prune_dummy_loads_stores` may strip its initializing store.
/// 2. Any local dereferenced (`projections[0] == Deref`) in a reachable block
///    must have at least one initializing root `Store` or root `BorrowMut`
///    (prevents uninitialized pointer dereferences after store pruning).
fn validate_memory_local_invariants(
    func: &AmirFunc,
    reachable: &crate::bitset::BitSet<BlockId>,
    fallback_span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    let mut root_written = vec![false; func.locals.len()];
    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(BlockId::from_usize(bi))
            || block.statements.end_usize() > func.stmts.len()
        {
            continue;
        }
        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            match stmt {
                AmirStmt::Store { lhs, .. } if lhs.projections.is_empty() => {
                    if let Some(slot) = root_written.get_mut(lhs.local.as_usize()) {
                        *slot = true;
                    }
                }
                AmirStmt::Assign {
                    rhs: AmirRvalue::BorrowMut(place),
                    ..
                } if place.projections.is_empty() => {
                    if let Some(slot) = root_written.get_mut(place.local.as_usize()) {
                        *slot = true;
                    }
                }
                _ => {}
            }
        }
    }

    let mut reported_non_mem = vec![false; func.locals.len()];
    let mut reported_uninit_deref = vec![false; func.locals.len()];

    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(BlockId::from_usize(bi))
            || block.statements.end_usize() > func.stmts.len()
        {
            continue;
        }
        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            let place = match stmt {
                AmirStmt::Assign {
                    rhs: AmirRvalue::Borrow(p) | AmirRvalue::BorrowMut(p),
                    ..
                } => Some(p),
                AmirStmt::Assign {
                    rhs: AmirRvalue::Load(p),
                    ..
                } if !p.projections.is_empty() => Some(p),
                AmirStmt::Store { lhs, .. } if !lhs.projections.is_empty() => Some(lhs),
                _ => None,
            };
            let Some(place) = place else {
                continue;
            };
            let idx = place.local.as_usize();
            let Some(local) = func.locals.get(idx) else {
                continue;
            };
            let diag_span = if local.span.start != local.span.end {
                local.span
            } else {
                fallback_span
            };
            if !local.is_memory && !reported_non_mem[idx] {
                reported_non_mem[idx] = true;
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "RFC 0045: local s{idx} used in Borrow or projected Load/Store must have is_memory=true (OSSA-MEM)"
                    ),
                    diag_span,
                ));
            }
            if matches!(
                place.projections.first(),
                Some(crate::amir::AmirProjection::Deref)
            ) && !root_written[idx]
                && !reported_uninit_deref[idx]
            {
                reported_uninit_deref[idx] = true;
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "RFC 0045: local s{idx} is dereferenced via projection without any initializing Store (OSSA-MEM)"
                    ),
                    diag_span,
                ));
            }
        }
    }
}

/// RFC 0045 Phase 3 (`OSSA-EQ`):
/// Raw `BinaryOp::Equal` / `BinaryOp::NotEqual` must never reach backends with
/// aggregate operands (`Named` struct/enum, `Tuple`, `Array`, `Option`, `Result`).
/// Aggregate equality must be lowered structurally via `lower_value_equality`.
fn validate_no_raw_aggregate_equality(
    func: &AmirFunc,
    reachable: &crate::bitset::BitSet<BlockId>,
    interner: &TypeInterner,
    fallback_span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(BlockId::from_usize(bi))
            || block.statements.end_usize() > func.stmts.len()
        {
            continue;
        }
        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            let AmirStmt::Assign {
                lhs,
                rhs:
                    AmirRvalue::Binary {
                        op: crate::ops::BinaryOp::Equal | crate::ops::BinaryOp::NotEqual,
                        left,
                        ..
                    },
            } = stmt
            else {
                continue;
            };
            let Some(ty_id) = operand_type(func, left, interner) else {
                continue;
            };
            let is_aggregate = matches!(
                interner.resolve(ty_id),
                ArType::Named(_, _)
                    | ArType::Tuple(_)
                    | ArType::Array(_, _)
                    | ArType::ConstArray(_, _)
                    | ArType::Option(_)
                    | ArType::Result(_, _)
            );
            if is_aggregate {
                let diag_span = func
                    .temps
                    .get(lhs.as_usize())
                    .map(|m| m.span)
                    .filter(|s| s.start != s.end)
                    .unwrap_or(fallback_span);
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "RFC 0045: raw Equal/NotEqual on aggregate type '{}' reached AMIR for temp _{} (OSSA-EQ)",
                        type_name(interner, ty_id),
                        lhs.as_usize()
                    ),
                    diag_span,
                ));
            }
        }
    }
}

/// RFC 0045 Phase 3 (`OSSA-LINEAR`):
/// Across reachable CFG paths (intra-block and inter-block), a non-Copy owning
/// temp (excluding return slot `_0`, `RefMut`, and `MutSlice`) must not be
/// consumed by `AmirOperand::Move` more than once without an intervening
/// redefinition.
fn validate_linear_temp_moves(
    func: &AmirFunc,
    reachable: &crate::bitset::BitSet<BlockId>,
    interner: &TypeInterner,
    fallback_span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    use crate::amir::TempId;
    use crate::bitset::BitSet;
    use std::collections::VecDeque;

    let n_blocks = func.blocks.len();
    let n_temps = func.temps.len();
    if n_blocks == 0 || n_temps == 0 {
        return;
    }

    let is_linear_owning_temp = |t: TempId| -> bool {
        let idx = t.as_usize();
        if idx == 0 {
            return false;
        }
        let Some(meta) = func.temps.get(idx) else {
            return false;
        };
        !meta.is_copy
            && !matches!(
                interner.resolve(meta.ty),
                ArType::RefMut(_) | ArType::MutSlice(_)
            )
    };

    let clear_block_params = |bi: usize, state: &mut BitSet<TempId>| {
        let Some(block) = func.blocks.get(bi) else {
            return;
        };
        let p_start = block.params.start_usize();
        let p_len = block.params.len_usize();
        if p_start <= func.block_params.len() && p_len <= func.block_params.len() - p_start {
            for bp in func.block_params(block.params) {
                state.remove(bp.id);
            }
        }
    };

    // Phase A: deterministic forward MAY-moved fixpoint without emitting diagnostics.
    let mut in_moved: Vec<BitSet<TempId>> = (0..n_blocks)
        .map(|_| BitSet::with_capacity(n_temps))
        .collect();
    let mut queue = VecDeque::new();
    let mut in_queue = vec![false; n_blocks];
    for (bi, queued) in in_queue.iter_mut().enumerate() {
        if reachable.contains(BlockId::from_usize(bi)) {
            queue.push_back(bi);
            *queued = true;
        }
    }

    let max_steps = n_blocks.saturating_mul(16).max(64);
    let mut steps = 0usize;
    while let Some(bi) = queue.pop_front() {
        in_queue[bi] = false;
        if steps >= max_steps {
            break;
        }
        steps += 1;
        let block = &func.blocks[bi];
        if block.statements.end_usize() > func.stmts.len() {
            continue;
        }

        let mut out_body = in_moved[bi].clone();
        clear_block_params(bi, &mut out_body);

        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            crate::amir::visit::for_each_stmt_operand(stmt, |op| {
                if let AmirOperand::Move(t) = op
                    && is_linear_owning_temp(*t)
                {
                    out_body.insert(*t);
                }
            });
            match stmt {
                AmirStmt::Assign { lhs, .. } => {
                    out_body.remove(*lhs);
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => {
                    out_body.remove(*lhs);
                }
                _ => {}
            }
        }
        match &block.terminator {
            AmirTerminator::Branch {
                condition: AmirOperand::Move(t),
                ..
            }
            | AmirTerminator::SwitchInt {
                discriminant: AmirOperand::Move(t),
                ..
            } if is_linear_owning_temp(*t) => {
                out_body.insert(*t);
            }
            _ => {}
        }

        let mut propagate = |target: BlockId, args: &[AmirOperand]| {
            let ti = target.as_usize();
            if ti >= n_blocks || !reachable.contains(target) {
                return;
            }
            let mut edge_state = out_body.clone();
            for op in args {
                if let AmirOperand::Move(t) = op
                    && is_linear_owning_temp(*t)
                {
                    edge_state.insert(*t);
                }
            }
            clear_block_params(ti, &mut edge_state);
            if in_moved[ti].union_with(&edge_state) && !in_queue[ti] {
                queue.push_back(ti);
                in_queue[ti] = true;
            }
        };

        match &block.terminator {
            AmirTerminator::Goto { target, args } => propagate(*target, args),
            AmirTerminator::Branch {
                if_true,
                true_args,
                if_false,
                false_args,
                ..
            } => {
                propagate(*if_true, true_args);
                propagate(*if_false, false_args);
            }
            AmirTerminator::SwitchInt {
                targets, otherwise, ..
            } => {
                for (_, target, args) in targets {
                    propagate(*target, args);
                }
                propagate(otherwise.0, &otherwise.1);
            }
            AmirTerminator::Suspend { resume, args, .. } => propagate(*resume, args),
            AmirTerminator::Return | AmirTerminator::Trap(_) | AmirTerminator::Unreachable => {}
        }
    }

    // Phase B: single deterministic pass emitting at most one diagnostic per (block, temp).
    let mut reported_in_block: smallvec::SmallVec<[usize; 8]> = smallvec::SmallVec::new();
    let emit_duplicate = |bi: usize,
                          idx: usize,
                          reported: &mut smallvec::SmallVec<[usize; 8]>,
                          diags: &mut Vec<Diagnostic>| {
        if reported.contains(&idx) {
            return;
        }
        reported.push(idx);
        let diag_span = func
            .temps
            .get(idx)
            .map(|m| m.span)
            .filter(|s| s.start != s.end)
            .unwrap_or(fallback_span);
        diags.push(Diagnostic::ice(
            DiagCode::ICEGEN002,
            format!("RFC 0045: non-Copy temp _{idx} moved more than once in bb{bi} (OSSA-LINEAR)"),
            diag_span,
        ));
    };

    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(BlockId::from_usize(bi))
            || block.statements.end_usize() > func.stmts.len()
        {
            continue;
        }
        reported_in_block.clear();
        let mut moved = in_moved[bi].clone();
        clear_block_params(bi, &mut moved);

        let check_move = |op: &AmirOperand,
                          moved: &mut BitSet<TempId>,
                          reported: &mut smallvec::SmallVec<[usize; 8]>,
                          diags: &mut Vec<Diagnostic>| {
            let AmirOperand::Move(t) = op else {
                return;
            };
            if !is_linear_owning_temp(*t) {
                return;
            }
            let idx = t.as_usize();
            if moved.contains(*t) {
                emit_duplicate(bi, idx, reported, diags);
            } else {
                moved.insert(*t);
            }
        };

        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            crate::amir::visit::for_each_stmt_operand(stmt, |op| {
                check_move(op, &mut moved, &mut reported_in_block, diags);
            });
            match stmt {
                AmirStmt::Assign { lhs, .. } => {
                    moved.remove(*lhs);
                }
                AmirStmt::Call { lhs: Some(lhs), .. } => {
                    moved.remove(*lhs);
                }
                _ => {}
            }
        }
        match &block.terminator {
            AmirTerminator::Branch { condition, .. } => {
                check_move(condition, &mut moved, &mut reported_in_block, diags);
            }
            AmirTerminator::SwitchInt { discriminant, .. } => {
                check_move(discriminant, &mut moved, &mut reported_in_block, diags);
            }
            _ => {}
        }

        // Terminator edges (`Branch` true/false arms, `SwitchInt` targets) are
        // mutually exclusive: moving the same temp on two different outgoing
        // edges is linear, not a duplicate move. Only moves within the same
        // edge (or already moved on an incoming path / block body) violate linearity.
        let mut check_edge_args = |args: &[AmirOperand]| {
            let mut moved_on_edge: smallvec::SmallVec<[usize; 4]> = smallvec::SmallVec::new();
            for op in args {
                let AmirOperand::Move(t) = op else {
                    continue;
                };
                if !is_linear_owning_temp(*t) {
                    continue;
                }
                let idx = t.as_usize();
                if moved.contains(*t) || moved_on_edge.contains(&idx) {
                    emit_duplicate(bi, idx, &mut reported_in_block, diags);
                } else {
                    moved_on_edge.push(idx);
                }
            }
        };
        match &block.terminator {
            AmirTerminator::Goto { args, .. } => check_edge_args(args),
            AmirTerminator::Branch {
                true_args,
                false_args,
                ..
            } => {
                check_edge_args(true_args);
                check_edge_args(false_args);
            }
            AmirTerminator::SwitchInt {
                targets, otherwise, ..
            } => {
                for (_, _, args) in targets {
                    check_edge_args(args);
                }
                check_edge_args(&otherwise.1);
            }
            AmirTerminator::Suspend { args, .. } => check_edge_args(args),
            AmirTerminator::Return | AmirTerminator::Trap(_) | AmirTerminator::Unreachable => {}
        }
    }
}

/// RFC 0045 Phase 3 (`OSSA-DEF`):
/// Every temp operand read in a reachable basic block must have a definition
/// (parameter, block parameter, statement LHS, or call destination).
fn validate_defined_temps(
    func: &AmirFunc,
    reachable: &crate::bitset::BitSet<BlockId>,
    fallback_span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    let n_temps = func.temps.len();
    let mut defined = vec![false; n_temps];
    for &p in &func.params {
        if let Some(slot) = defined.get_mut(p.as_usize()) {
            *slot = true;
        }
    }
    if let Some(recv) = &func.receiver
        && let Some(slot) = defined.get_mut(recv.temp.as_usize())
    {
        *slot = true;
    }
    for (bi, block) in func.blocks.iter().enumerate() {
        let p_start = block.params.start_usize();
        let p_len = block.params.len_usize();
        if p_start <= func.block_params.len() && p_len <= func.block_params.len() - p_start {
            for bp in func.block_params(block.params) {
                if let Some(slot) = defined.get_mut(bp.id.as_usize()) {
                    *slot = true;
                }
            }
        }
        if block.statements.end_usize() > func.stmts.len() {
            continue;
        }
        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            let lhs = match stmt {
                AmirStmt::Assign { lhs, .. } => Some(*lhs),
                AmirStmt::Call { lhs, .. } => *lhs,
                _ => None,
            };
            if let Some(t) = lhs
                && let Some(slot) = defined.get_mut(t.as_usize())
            {
                *slot = true;
            }
        }
    }

    let mut reported = vec![false; n_temps];
    for (bi, block) in func.blocks.iter().enumerate() {
        if !reachable.contains(BlockId::from_usize(bi))
            || block.statements.end_usize() > func.stmts.len()
        {
            continue;
        }
        let mut check_use = |op: &AmirOperand| {
            let (AmirOperand::Copy(t) | AmirOperand::Move(t)) = op else {
                return;
            };
            let idx = t.as_usize();
            if idx < n_temps && !defined[idx] && !reported[idx] {
                reported[idx] = true;
                let diag_span = func
                    .temps
                    .get(idx)
                    .map(|m| m.span)
                    .filter(|s| s.start != s.end)
                    .unwrap_or(fallback_span);
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!("RFC 0045: temp _{idx} used in bb{bi} has no definition (OSSA-DEF)"),
                    diag_span,
                ));
            }
        };
        for stmt in func.block_stmts(BlockId::from_usize(bi)) {
            crate::amir::visit::for_each_stmt_operand(stmt, &mut check_use);
        }
        crate::amir::visit::for_each_terminator_operand(&block.terminator, &mut check_use);
    }
}

/// RFC 0045 (Laws 1 & 2): prevent lowering/optimization passes from shallow-copying
/// a non-Copy element via `IndexAccess` or extracting a non-Copy field via
/// `FieldAccess` from a local-backed `Copy` operand and re-owning it in a `Store`
/// or aggregate constructor.
fn validate_non_copy_projections(
    func: &AmirFunc,
    fallback_span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    let mut local_backed_temps = vec![false; func.temps.len()];
    let mut field_copy_non_copy_temps = vec![false; func.temps.len()];

    for stmt in func.stmts.payloads.iter() {
        let AmirStmt::Assign { lhs, rhs } = stmt else {
            continue;
        };
        let Some(lhs_meta) = func.temps.get(lhs.as_usize()) else {
            continue;
        };
        match rhs {
            AmirRvalue::Load(_) => {
                local_backed_temps[lhs.as_usize()] = true;
            }
            AmirRvalue::IndexAccess {
                base: AmirOperand::Copy(_),
                ..
            } if !lhs_meta.is_copy => {
                let diag_span = if lhs_meta.span.start != lhs_meta.span.end {
                    lhs_meta.span
                } else {
                    fallback_span
                };
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "RFC 0045: IndexAccess cannot extract non-Copy temp _{} from Copy operand (OSSA-COPY)",
                        lhs.as_usize()
                    ),
                    diag_span,
                ));
            }
            AmirRvalue::FieldAccess {
                base: AmirOperand::Copy(base_t),
                ..
            } if !lhs_meta.is_copy
                && local_backed_temps
                    .get(base_t.as_usize())
                    .copied()
                    .unwrap_or(false) =>
            {
                field_copy_non_copy_temps[lhs.as_usize()] = true;
            }
            _ => {}
        }
    }

    if !field_copy_non_copy_temps.iter().any(|&flag| flag) {
        return;
    }

    for stmt in func.stmts.payloads.iter() {
        let check_op = |op: &AmirOperand, diags: &mut Vec<Diagnostic>| {
            if let AmirOperand::Copy(t) | AmirOperand::Move(t) = op
                && field_copy_non_copy_temps
                    .get(t.as_usize())
                    .copied()
                    .unwrap_or(false)
            {
                let span = func
                    .temps
                    .get(t.as_usize())
                    .map(|m| m.span)
                    .filter(|s| s.start != s.end)
                    .unwrap_or(fallback_span);
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    format!(
                        "RFC 0045: non-Copy temp _{} extracted via FieldAccess from local-backed Copy cannot be stored or re-wrapped (OSSA-COPY)",
                        t.as_usize()
                    ),
                    span,
                ));
            }
        };
        match stmt {
            AmirStmt::Store { rhs, .. } => check_op(rhs, diags),
            AmirStmt::Assign {
                rhs:
                    AmirRvalue::EnumConstruct {
                        payload: Some(op), ..
                    },
                ..
            } => check_op(op, diags),
            AmirStmt::Assign {
                rhs: AmirRvalue::Array { items } | AmirRvalue::Tuple { items },
                ..
            } => {
                for op in items {
                    check_op(op, diags);
                }
            }
            _ => {}
        }
    }
}

fn is_scalar_select_type(ty: &ArType) -> bool {
    matches!(
        ty,
        ArType::Primitive(Primitive::Bool | Primitive::Char) | ArType::Ptr(_)
    ) || matches!(ty, ArType::Primitive(primitive) if primitive.is_numeric())
}

fn validate_scalar_selects(
    func: &AmirFunc,
    interner: &TypeInterner,
    span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    for stmt in func.stmts.payloads.iter() {
        let AmirStmt::Assign {
            lhs,
            rhs:
                AmirRvalue::Select {
                    condition,
                    if_true,
                    if_false,
                },
        } = stmt
        else {
            continue;
        };
        let Some(result_ty_id) = func.temps.get(lhs.as_usize()).map(|temp| temp.ty) else {
            continue;
        };
        let result = interner.resolve(result_ty_id);
        let arm_valid = |op: &AmirOperand| match operand_type(func, op, interner) {
            Some(op_ty) => edge_types_compatible(interner, op_ty, result_ty_id),
            None => match op {
                AmirOperand::Constant(AmirConstant::Pool(_)) => {
                    matches!(result, ArType::Primitive(_))
                }
                AmirOperand::Constant(AmirConstant::Nil) => matches!(result, ArType::Ptr(_)),
                _ => false,
            },
        };
        let cond_ok = operand_type(func, condition, interner)
            .is_some_and(|ty| interner.resolve(ty) == ArType::Primitive(Primitive::Bool));
        if !is_scalar_select_type(&result)
            || !cond_ok
            || !arm_valid(if_true)
            || !arm_valid(if_false)
        {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "invalid scalar select operand or result type for temp _{} (SELECT-TYPE)",
                    lhs.as_usize()
                ),
                span,
            ));
        }
    }
}

fn validate_gen_operations(func: &AmirFunc, interner: &TypeInterner, diags: &mut Vec<Diagnostic>) {
    let mut borrowed_results = Vec::new();
    for stmt_id in func.stmts.iter_ids() {
        let Some(stmt) = func.stmts.get(stmt_id) else {
            continue;
        };
        let AmirStmt::Assign { lhs, rhs } = stmt else {
            continue;
        };
        let Some(result_ty) = func.temps.get(lhs.as_usize()).map(|temp| temp.ty) else {
            continue;
        };

        match rhs {
            AmirRvalue::GenInsert {
                value,
                payload_ty,
                origin,
                ..
            } => {
                require_gen_ref_type(interner, result_ty, *origin, "GenInsert result", diags);
                require_payload_operand(
                    func,
                    interner,
                    value,
                    *payload_ty,
                    *origin,
                    "GenInsert payload",
                    diags,
                );
            }
            AmirRvalue::GenGet {
                gen_ref,
                payload_ty,
                origin,
                ..
            } => {
                if !func.temps[lhs.as_usize()].is_copy {
                    borrowed_results.push((*lhs, *origin));
                }
                require_gen_ref_operand(func, interner, gen_ref, *origin, diags);
                if result_ty != *payload_ty {
                    diags.push(Diagnostic::ice(
                        DiagCode::ICEGEN002,
                        format!(
                            "Gen operation result type {} differs from declared payload type {} (GEN-TYPE)",
                            type_name(interner, result_ty),
                            type_name(interner, *payload_ty)
                        ),
                        *origin,
                    ));
                }
            }
            AmirRvalue::GenRemove {
                gen_ref,
                payload_ty,
                origin,
                ..
            } => {
                require_gen_ref_operand(func, interner, gen_ref, *origin, diags);
                if result_ty != *payload_ty {
                    diags.push(Diagnostic::ice(
                        DiagCode::ICEGEN002,
                        format!(
                            "Gen operation result type {} differs from declared payload type {} (GEN-TYPE)",
                            type_name(interner, result_ty),
                            type_name(interner, *payload_ty)
                        ),
                        *origin,
                    ));
                }
            }
            AmirRvalue::GenSet {
                gen_ref,
                value,
                payload_ty,
                origin,
                ..
            } => {
                require_gen_ref_type(interner, result_ty, *origin, "GenSet result", diags);
                require_gen_ref_operand(func, interner, gen_ref, *origin, diags);
                require_payload_operand(
                    func,
                    interner,
                    value,
                    *payload_ty,
                    *origin,
                    "GenSet payload",
                    diags,
                );
            }
            AmirRvalue::GenUpsert {
                gen_ref,
                value,
                payload_ty,
                origin,
                ..
            } => {
                require_gen_ref_type(interner, result_ty, *origin, "GenUpsert result", diags);
                if !matches!(
                    gen_ref,
                    AmirOperand::Constant(crate::amir::AmirConstant::Nil)
                ) {
                    require_gen_ref_operand(func, interner, gen_ref, *origin, diags);
                }
                require_payload_operand(
                    func,
                    interner,
                    value,
                    *payload_ty,
                    *origin,
                    "GenUpsert payload",
                    diags,
                );
            }
            _ => {}
        }
    }

    for (borrowed, origin) in borrowed_results {
        validate_borrowed_gen_result(func, borrowed, origin, diags);
    }
}

fn validate_borrowed_gen_result(
    func: &AmirFunc,
    borrowed: crate::amir::TempId,
    origin: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    let references = |operand: &AmirOperand| matches!(operand, AmirOperand::Copy(temp) | AmirOperand::Move(temp) if *temp == borrowed);
    for stmt in func.stmts.payloads.iter() {
        let AmirStmt::Assign { lhs, rhs } = stmt else {
            let used = match stmt {
                AmirStmt::Store { rhs, .. } | AmirStmt::Free(rhs) | AmirStmt::ArenaRewind(rhs) => {
                    references(rhs)
                }
                AmirStmt::Call { callee, args, .. } => {
                    references(callee) || args.iter().any(references)
                }
                AmirStmt::VectorStoreUnaligned { dest, value } => {
                    references(dest) || references(value)
                }
                AmirStmt::Assert { condition, .. } | AmirStmt::Assume(condition) => {
                    references(condition)
                }
                AmirStmt::ObserveContractViolation
                | AmirStmt::Destroy(_)
                | AmirStmt::StorageLive(_)
                | AmirStmt::StorageDead(_)
                | AmirStmt::Nop => false,
                AmirStmt::Assign { .. } => false,
            };
            if used {
                borrowed_gen_escape(origin, borrowed, diags);
            }
            continue;
        };
        if *lhs == borrowed && matches!(rhs, AmirRvalue::GenGet { .. }) {
            continue;
        }
        let mut used = false;
        crate::amir::for_each_rvalue_operand(rhs, |operand| used |= references(operand));
        if !used {
            continue;
        }
        let safe_projection = match rhs {
            AmirRvalue::FieldAccess { base, .. }
            | AmirRvalue::Len(base)
            | AmirRvalue::SliceData(base)
            | AmirRvalue::Discriminant { value: base }
            | AmirRvalue::EnumPayload { value: base, .. } => references(base),
            AmirRvalue::IndexAccess { base, index, .. } => references(base) && !references(index),
            _ => false,
        };
        if !safe_projection {
            borrowed_gen_escape(origin, borrowed, diags);
        }
    }

    for block in &func.blocks {
        let used = match &block.terminator {
            AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => false,
            AmirTerminator::Goto { args, .. } => args.iter().any(references),
            AmirTerminator::Branch {
                condition,
                true_args,
                false_args,
                ..
            } => {
                references(condition)
                    || true_args.iter().any(references)
                    || false_args.iter().any(references)
            }
            AmirTerminator::SwitchInt {
                discriminant,
                targets,
                otherwise,
            } => {
                references(discriminant)
                    || targets
                        .iter()
                        .any(|(_, _, args)| args.iter().any(references))
                    || otherwise.1.iter().any(references)
            }
            AmirTerminator::Suspend { future, args, .. } => {
                references(future) || args.iter().any(references)
            }
        };
        if used {
            borrowed_gen_escape(origin, borrowed, diags);
        }
    }
}

fn borrowed_gen_escape(
    origin: crate::Span,
    borrowed: crate::amir::TempId,
    diags: &mut Vec<Diagnostic>,
) {
    diags.push(Diagnostic::ice(
        DiagCode::ICEGEN002,
        format!(
            "borrowed non-Copy GenGet result _{} escapes a projection-only use (GEN-BORROW)",
            borrowed.as_usize()
        ),
        origin,
    ));
}

fn require_payload_operand(
    func: &AmirFunc,
    interner: &TypeInterner,
    operand: &AmirOperand,
    expected: TypeId,
    origin: crate::Span,
    label: &str,
    diags: &mut Vec<Diagnostic>,
) {
    let Some(actual) = operand_type(func, operand, interner) else {
        return;
    };
    if actual != expected {
        diags.push(Diagnostic::ice(
            DiagCode::ICEGEN002,
            format!(
                "{label} has type {}, but operation declares payload type {} (GEN-TYPE)",
                type_name(interner, actual),
                type_name(interner, expected)
            ),
            origin,
        ));
    }
}

fn require_gen_ref_operand(
    func: &AmirFunc,
    interner: &TypeInterner,
    operand: &AmirOperand,
    origin: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    let Some(actual) = operand_type(func, operand, interner) else {
        return;
    };
    require_gen_ref_type(interner, actual, origin, "Gen operation handle", diags);
}

fn require_gen_ref_type(
    interner: &TypeInterner,
    actual: TypeId,
    origin: crate::Span,
    label: &str,
    diags: &mut Vec<Diagnostic>,
) {
    if !matches!(interner.resolve(actual), ArType::GenRef) {
        diags.push(Diagnostic::ice(
            DiagCode::ICEGEN002,
            format!(
                "{label} has type {}, expected GenRef (GEN-TYPE)",
                type_name(interner, actual)
            ),
            origin,
        ));
    }
}

fn is_valid_terminator(term: &AmirTerminator) -> bool {
    matches!(
        term,
        AmirTerminator::Return
            | AmirTerminator::Goto { .. }
            | AmirTerminator::Branch { .. }
            | AmirTerminator::SwitchInt { .. }
            | AmirTerminator::Suspend { .. }
            | AmirTerminator::Unreachable
            | AmirTerminator::Trap(_)
    )
}

fn terminator_targets(term: &AmirTerminator) -> Vec<BlockId> {
    match term {
        AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {
            Vec::new()
        }
        AmirTerminator::Goto { target, .. } => vec![*target],
        AmirTerminator::Branch {
            if_true, if_false, ..
        } => vec![*if_true, *if_false],
        AmirTerminator::SwitchInt {
            targets, otherwise, ..
        } => {
            let mut v: Vec<BlockId> = targets.iter().map(|(_, b, _)| *b).collect();
            v.push(otherwise.0);
            v
        }
        AmirTerminator::Suspend { resume, .. } => vec![*resume],
    }
}

fn for_each_terminator_edge(term: &AmirTerminator, mut f: impl FnMut(BlockId, &[AmirOperand])) {
    match term {
        AmirTerminator::Return | AmirTerminator::Unreachable | AmirTerminator::Trap(_) => {}
        AmirTerminator::Goto { target, args } => f(*target, args),
        AmirTerminator::Branch {
            if_true,
            true_args,
            if_false,
            false_args,
            ..
        } => {
            f(*if_true, true_args);
            f(*if_false, false_args);
        }
        AmirTerminator::SwitchInt {
            targets, otherwise, ..
        } => {
            for (_, target, args) in targets {
                f(*target, args);
            }
            f(otherwise.0, &otherwise.1);
        }
        AmirTerminator::Suspend { resume, args, .. } => f(*resume, args),
    }
}

fn operand_type(func: &AmirFunc, operand: &AmirOperand, interner: &TypeInterner) -> Option<TypeId> {
    match operand {
        AmirOperand::Copy(temp) | AmirOperand::Move(temp) => {
            func.temps.get(temp.as_usize()).map(|temp| temp.ty)
        }
        AmirOperand::Constant(AmirConstant::Bool(_)) => {
            Some(interner.intern(ArType::Primitive(Primitive::Bool)))
        }
        AmirOperand::Constant(AmirConstant::Nil | AmirConstant::Pool(_))
        | AmirOperand::FunctionRef(_)
        | AmirOperand::GlobalRef(_) => None,
    }
}

fn type_name(interner: &TypeInterner, ty: TypeId) -> String {
    format!("{:?}", interner.resolve(ty))
}

fn edge_types_compatible(interner: &TypeInterner, actual: TypeId, expected: TypeId) -> bool {
    if actual == expected {
        return true;
    }
    let actual = interner.resolve(actual);
    let expected = interner.resolve(expected);
    actual.literal_absorbs(&expected) || expected.literal_absorbs(&actual)
}

/// Native vector IR has a closed type/operation matrix. Reject malformed IR
/// before any backend invokes a verifier or indexes an immediate lane/mask.
fn vector_lane_matches(ty: &ArType, lane: crate::types::Primitive) -> bool {
    use crate::types::Primitive;
    matches!(
        (ty, lane),
        (ArType::Primitive(actual), expected)
            if *actual == expected || (*actual == Primitive::Int && expected == Primitive::I32)
    )
}

fn validate_vector_operations(
    func: &AmirFunc,
    interner: &TypeInterner,
    span: crate::Span,
    diags: &mut Vec<Diagnostic>,
) {
    for stmt in func.stmts.payloads.iter() {
        if let AmirStmt::Assert { condition, .. } | AmirStmt::Assume(condition) = stmt {
            let cond_ty = operand_type(func, condition, interner).map(|id| interner.resolve(id));
            if !matches!(
                cond_ty,
                Some(ArType::Primitive(Primitive::Bool) | ArType::Error)
            ) {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    "contract Assert/Assume condition must have bool type (CONTRACT-TYPE)"
                        .to_string(),
                    span,
                ));
            }
            continue;
        }
        if let AmirStmt::VectorStoreUnaligned { dest, value } = stmt {
            let dest_ty = operand_type(func, dest, interner).map(|id| interner.resolve(id));
            let val_ty = operand_type(func, value, interner).map(|id| interner.resolve(id));
            let ok = matches!(
                (dest_ty, val_ty),
                (Some(ArType::MutSlice(elem)), Some(ArType::Vector(shape)))
                    if vector_lane_matches(&interner.resolve(elem), shape.lane())
            );
            if !ok {
                diags.push(Diagnostic::ice(
                    DiagCode::ICEGEN002,
                    "invalid VectorStoreUnaligned operand types (SIMD-TYPE)",
                    span,
                ));
            }
            continue;
        }
        let AmirStmt::Assign { lhs, rhs } = stmt else {
            continue;
        };
        let Some(result) = func
            .temps
            .get(lhs.as_usize())
            .map(|temp| interner.resolve(temp.ty))
        else {
            continue;
        };
        let operand = |value: &AmirOperand| {
            operand_type(func, value, interner).map(|id| interner.resolve(id))
        };
        let same = |value: &AmirOperand| operand(value).as_ref() == Some(&result);
        let valid = match rhs {
            AmirRvalue::VectorOp { op, left, right } => {
                matches!(result, ArType::Vector(shape) if op.supports(shape))
                    && same(left)
                    && same(right)
            }
            AmirRvalue::VectorCompare { left, right, .. } => {
                result == ArType::Vector(crate::types::VectorType::U8x16)
                    && matches!(operand(left), Some(ArType::Vector(_)))
                    && operand(left) == operand(right)
            }
            AmirRvalue::VectorSelect {
                mask,
                if_true,
                if_false,
            } => {
                matches!(result, ArType::Vector(_))
                    && operand(mask) == Some(ArType::Vector(crate::types::VectorType::U8x16))
                    && same(if_true)
                    && same(if_false)
            }
            AmirRvalue::VectorSplat { value } => {
                matches!(
                    result,
                    ArType::Vector(shape)
                        if operand(value)
                            .as_ref()
                            .is_some_and(|ty| vector_lane_matches(ty, shape.lane()))
                )
            }
            AmirRvalue::VectorShuffle { left, right, mask } => {
                matches!(result, ArType::Vector(_))
                    && same(left)
                    && same(right)
                    && mask.iter().all(|index| *index < 32)
            }
            AmirRvalue::VectorExtractLane { vector, lane } => {
                matches!(
                    operand(vector),
                    Some(ArType::Vector(shape))
                        if *lane < shape.lanes() && vector_lane_matches(&result, shape.lane())
                )
            }
            AmirRvalue::VectorInsertLane {
                vector,
                lane,
                value,
            } => {
                matches!(
                    result,
                    ArType::Vector(shape)
                        if *lane < shape.lanes()
                            && operand(value)
                                .as_ref()
                                .is_some_and(|ty| vector_lane_matches(ty, shape.lane()))
                ) && same(vector)
            }
            AmirRvalue::VectorBitmask { vector } => {
                operand(vector) == Some(ArType::Vector(crate::types::VectorType::U8x16))
                    && result == ArType::Primitive(crate::types::Primitive::U32)
            }
            AmirRvalue::VectorLoadUnaligned { source } => {
                matches!(
                    (operand(source), &result),
                    (
                        Some(ArType::Slice(elem) | ArType::MutSlice(elem)),
                        ArType::Vector(shape)
                    ) if vector_lane_matches(&interner.resolve(elem), shape.lane())
                )
            }
            AmirRvalue::VectorUnary { op, operand: arg } => {
                matches!(result, ArType::Vector(shape) if op.supports(shape)) && same(arg)
            }
            AmirRvalue::VectorShift { op, vector, amount } => {
                matches!(result, ArType::Vector(shape) if op.supports(shape))
                    && same(vector)
                    && operand(amount) == Some(ArType::Primitive(crate::types::Primitive::U32))
            }
            AmirRvalue::VectorFma { a, b, c } => {
                matches!(result, ArType::Vector(shape) if shape.lane().is_float())
                    && same(a)
                    && same(b)
                    && same(c)
            }
            AmirRvalue::VectorReduce { op, vector } => {
                matches!(
                    operand(vector),
                    Some(ArType::Vector(shape))
                        if op.supports(shape) && vector_lane_matches(&result, shape.lane())
                )
            }
            _ => continue,
        };
        if !valid {
            diags.push(Diagnostic::ice(
                DiagCode::ICEGEN002,
                format!(
                    "invalid vector operand, operation or immediate for temp _{} (SIMD-TYPE)",
                    lhs.as_usize()
                ),
                span,
            ));
        }
    }
}
