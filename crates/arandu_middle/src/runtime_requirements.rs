//! Unified AMIR-level runtime requirements analysis (RFC 0027 / RFC 0017).
//!
//! Computes a single backend-agnostic [`RuntimeRequirements`] summary from
//! validated AMIR using the shared statement/terminator visitors, so backends
//! and freestanding gates share one classification source of truth.

use crate::SymbolTable;
use crate::amir::visit::{for_each_stmt_operand, for_each_terminator_operand};
use crate::amir::{AmirFunc, AmirOperand, AmirProgram, AmirRvalue, AmirStmt, AmirTerminator};
use crate::ops::{BinaryOp, UnaryOp};
use crate::types::{ArType, TypeInterner};

/// Runtime subsystems required by a function or program.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct RuntimeRequirements {
    pub task_arena: bool,
    pub gen_arena: bool,
    pub heap: bool,
    pub coroutine: bool,
    pub threads: bool,
    pub host_io: bool,
    pub cpu_features: bool,
    pub string_ops: bool,
    pub math_float: bool,
}

impl RuntimeRequirements {
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self {
            task_arena: self.task_arena || other.task_arena,
            gen_arena: self.gen_arena || other.gen_arena,
            heap: self.heap || other.heap,
            coroutine: self.coroutine || other.coroutine,
            threads: self.threads || other.threads,
            host_io: self.host_io || other.host_io,
            cpu_features: self.cpu_features || other.cpu_features,
            string_ops: self.string_ops || other.string_ops,
            math_float: self.math_float || other.math_float,
        }
    }

    /// True when the analyzed code requires no allocator, coroutine runtime,
    /// thread runtime, or host I/O (freestanding / bare-metal compatible).
    #[must_use]
    pub const fn is_freestanding_compatible(&self) -> bool {
        !self.task_arena
            && !self.gen_arena
            && !self.heap
            && !self.coroutine
            && !self.threads
            && !self.host_io
    }

    fn record_host_symbol(&mut self, name: &str) {
        if name == "ar_rt_cpu_has_feature" || name.ends_with("__ar_rt_cpu_has_feature") {
            self.cpu_features = true;
            return;
        }
        if name.starts_with("ar_rt_thread_")
            || name.starts_with("ar_rt_mutex_")
            || name.starts_with("ar_rt_rwlock_")
            || name.starts_with("ar_rt_condvar_")
            || name.starts_with("ar_rt_worker_")
            || name.starts_with("ar_native_thread_")
            || name.starts_with("ar_rt_native_thread_")
        {
            self.threads = true;
            return;
        }
        if name.starts_with("ar_rt_fs_")
            || name.starts_with("ar_fs_")
            || name.starts_with("ar_rt_net_")
            || name.starts_with("ar_net_")
            || name.starts_with("ar_socket_")
            || name.starts_with("ar_rt_env_")
            || name.starts_with("ar_env_")
            || name.starts_with("ar_rt_process_")
            || name.starts_with("ar_rt_io_")
            || name.starts_with("ar_println")
            || name.starts_with("ar_print")
        {
            self.host_io = true;
            return;
        }
        if name.starts_with("ar_rt_raw_malloc")
            || name.starts_with("ar_rt_raw_free")
            || name.starts_with("ar_vec_malloc")
            || name.starts_with("ar_vec_realloc")
            || name.starts_with("ar_vec_buf_free")
            || name.starts_with("ar_rt_alloc_aligned")
            || name.starts_with("ar_rt_free_aligned")
        {
            self.heap = true;
            return;
        }
        if name.starts_with("ar_string_") || name.starts_with("ar_str_") {
            self.string_ops = true;
        }
    }
}

fn visit_operand(req: &mut RuntimeRequirements, symbols: &SymbolTable, op: &AmirOperand) {
    if let AmirOperand::FunctionRef(sym) = op
        && let Some(def) = symbols.try_get(*sym)
    {
        req.record_host_symbol(symbols.host_func_name(def));
    }
}

/// Analyze the runtime subsystems required by a single AMIR function.
#[must_use]
pub fn analyze_func_runtime_requirements(
    func: &AmirFunc,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> RuntimeRequirements {
    let mut req = RuntimeRequirements::default();

    for temp in &func.temps {
        match interner.resolve(temp.ty) {
            ArType::Primitive(p) if p.is_float() => req.math_float = true,
            ArType::Vector(v) if v.lane().is_float() => req.math_float = true,
            _ => {}
        }
    }

    for stmt in func.stmts.payloads.iter() {
        for_each_stmt_operand(stmt, |op| visit_operand(&mut req, symbols, op));
        match stmt {
            AmirStmt::ArenaRewind(_) => req.task_arena = true,
            AmirStmt::Free(_) => req.heap = true,
            AmirStmt::Assign { rhs, .. } => match rhs {
                AmirRvalue::ArenaAlloc { .. } | AmirRvalue::ArenaCheckpoint => {
                    req.task_arena = true;
                }
                AmirRvalue::Alloc(_) => req.heap = true,
                AmirRvalue::GenInsert { .. }
                | AmirRvalue::GenGet { .. }
                | AmirRvalue::GenSet { .. }
                | AmirRvalue::GenUpsert { .. }
                | AmirRvalue::GenRemove { .. } => req.gen_arena = true,
                AmirRvalue::CoroutineReady { .. }
                | AmirRvalue::Unary {
                    op: UnaryOp::Await, ..
                } => req.coroutine = true,
                AmirRvalue::StringInterp { .. } | AmirRvalue::ToStr { .. } => {
                    req.string_ops = true;
                    req.heap = true;
                }
                AmirRvalue::Binary {
                    op: BinaryOp::RangeExclusive | BinaryOp::RangeInclusive,
                    ..
                } => req.coroutine = true,
                _ => {}
            },
            _ => {}
        }
    }

    for block in &func.blocks {
        for_each_terminator_operand(&block.terminator, |op| visit_operand(&mut req, symbols, op));
        if matches!(block.terminator, AmirTerminator::Suspend { .. }) {
            req.coroutine = true;
        }
    }

    req
}

/// Analyze the combined runtime subsystems required by an entire AMIR program.
#[must_use]
pub fn analyze_program_runtime_requirements(
    program: &AmirProgram,
    symbols: &SymbolTable,
    interner: &TypeInterner,
) -> RuntimeRequirements {
    program
        .funcs
        .iter()
        .fold(RuntimeRequirements::default(), |acc, func| {
            acc.union(analyze_func_runtime_requirements(func, symbols, interner))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SymbolId;
    use crate::amir::{
        AmirBasicBlock, AmirConstant, AmirStmtTable, AmirTemp, BlockId, GenArenaDomain, TempId,
    };
    use crate::cfg::compute_cfg_edges;
    use crate::layout::DenseRange;
    use crate::symbol_table::{ScopeId, Symbol, SymbolKind};
    use crate::types::Primitive;

    fn mk_func(
        stmts_list: Vec<AmirStmt>,
        term: AmirTerminator,
        interner: &TypeInterner,
    ) -> AmirFunc {
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let mut stmts = AmirStmtTable::default();
        let len = stmts_list.len();
        for s in stmts_list {
            stmts.push(s);
        }
        let blocks = vec![AmirBasicBlock {
            id: BlockId(0),
            params: DenseRange::empty(),
            statements: DenseRange::new(0, len),
            terminator: term,
        }];
        let cfg = compute_cfg_edges(&blocks);
        AmirFunc {
            symbol: SymbolId::new(0, 1),
            return_type: int_ty,
            receiver: None,
            params: vec![],
            locals: vec![],
            temps: vec![AmirTemp {
                id: TempId(0),
                ty: int_ty,
                is_copy: true,
                is_nullable: false,
                span: crate::Span::new(0, 0, 0),
            }],
            blocks,
            block_params: vec![],
            stmts,
            cfg,
        }
    }

    #[test]
    fn classifies_freestanding_and_runtime_features() {
        let interner = TypeInterner::new();
        let int_ty = interner.intern(ArType::Primitive(Primitive::Int));
        let symbols = SymbolTable::new(0);

        let pure = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::Use(AmirOperand::Constant(AmirConstant::Nil)),
            }],
            AmirTerminator::Return,
            &interner,
        );
        let req = analyze_func_runtime_requirements(&pure, &symbols, &interner);
        assert!(req.is_freestanding_compatible());
        assert!(!req.cpu_features);

        let arena = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::ArenaAlloc {
                    size: 16,
                    align: 8,
                    payload_ty: int_ty,
                },
            }],
            AmirTerminator::Return,
            &interner,
        );
        let req = analyze_func_runtime_requirements(&arena, &symbols, &interner);
        assert!(req.task_arena);
        assert!(!req.is_freestanding_compatible());

        let gen_func = mk_func(
            vec![AmirStmt::Assign {
                lhs: TempId(0),
                rhs: AmirRvalue::GenInsert {
                    value: AmirOperand::Constant(AmirConstant::Nil),
                    payload_ty: int_ty,
                    arena: GenArenaDomain::CompilerManaged,
                    origin: crate::Span::new(0, 0, 0),
                },
            }],
            AmirTerminator::Return,
            &interner,
        );
        let req = analyze_func_runtime_requirements(&gen_func, &symbols, &interner);
        assert!(req.gen_arena);
        assert!(!req.is_freestanding_compatible());

        let coro = mk_func(
            vec![],
            AmirTerminator::Suspend {
                future: AmirOperand::Constant(AmirConstant::Nil),
                resume: BlockId(0),
                args: vec![],
            },
            &interner,
        );
        let req = analyze_func_runtime_requirements(&coro, &symbols, &interner);
        assert!(req.coroutine);
        assert!(!req.is_freestanding_compatible());

        let cpu_sym = SymbolId::new(1, 7);
        let mut symbols = SymbolTable::new(0);
        symbols.imported_symbols_mut().insert(
            cpu_sym,
            Symbol {
                id: cpu_sym,
                name: "ar_rt_cpu_has_feature".into(),
                kind: SymbolKind::ExternFunc,
                span: crate::Span::new(0, 0, 0),
                scope: ScopeId(0),
                visibility: crate::Visibility::Public,
                lang_item: None,
            },
        );
        let cpu = mk_func(
            vec![AmirStmt::Call {
                lhs: Some(TempId(0)),
                callee: AmirOperand::FunctionRef(cpu_sym),
                args: smallvec::smallvec![],
                return_borrow: None,
            }],
            AmirTerminator::Return,
            &interner,
        );
        let req = analyze_func_runtime_requirements(&cpu, &symbols, &interner);
        assert!(req.cpu_features);
        assert!(req.is_freestanding_compatible());
    }
}
