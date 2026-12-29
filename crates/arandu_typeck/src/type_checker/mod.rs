use arandu_parser::Program;
use arandu_parser::ast_pool::{AstPool, ExprId};
use std::sync::Arc;

use crate::{Diagnostic, ResolutionResult, ResolvedNames, ScopeId, SymbolId, SymbolTable};

pub mod check;
pub mod constraints;
pub mod context;
pub mod errors;
mod infer;
pub mod info;
pub mod provenance;
pub mod solver;
pub mod synth;
pub mod types;

pub use info::{
    DeriveRecipe, EnumPayloadShape, ParamDefault, TypeInfo, reintern_type_cached, translate_type,
};

use constraints::{Constraint, ConstraintOrigin};
use context::TyCtx;
use types::{ArType, TypeId, TypeInterner};

// ── Results ─────────────────────────────────────────────────────────

/// Type-check output shared across Salsa queries and lowerings.
///
/// PERF.5: heavy tables live behind [`Arc`] so cloning a result (keystroke /
/// query fan-out in the future LSP) is O(1) atomic refcount ops. Diagnostics
/// stay owned — small and frequently extended.
///
/// Mutating `type_info` (e.g. HIR lower interning) uses [`Self::type_info_mut`]
/// (`Arc::make_mut`) so shared snapshots stay intact until uniquely owned.
#[derive(Debug, Clone)]
pub struct TypeCheckResult {
    pub symbols: Arc<SymbolTable>,
    pub resolved: Arc<ResolvedNames>,
    pub type_info: Arc<TypeInfo>,
    pub diagnostics: Vec<Diagnostic>,
}

impl TypeCheckResult {
    /// Empty shell used by cycle recovery and parse-error fallbacks.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            symbols: Arc::new(SymbolTable::default()),
            resolved: Arc::new(ResolvedNames::default()),
            type_info: Arc::new(TypeInfo::default()),
            diagnostics: Vec::new(),
        }
    }

    /// Unique mutable access to [`TypeInfo`] (clone-on-write via [`Arc::make_mut`]).
    pub fn type_info_mut(&mut self) -> &mut TypeInfo {
        Arc::make_mut(&mut self.type_info)
    }

    /// Unique mutable access to the symbol table.
    pub fn symbols_mut(&mut self) -> &mut SymbolTable {
        Arc::make_mut(&mut self.symbols)
    }
}

// ── Entry point ─────────────────────────────────────────────────────

/// Standalone type-check for tests or isolated modules.
/// Runs both signature and body checks.
#[must_use]
#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(resolution, program))]
pub fn type_check(
    resolution: ResolutionResult,
    program: &Program,
    target_info: TargetInfo,
) -> TypeCheckResult {
    let mut checker = TypeChecker::new(
        resolution.symbols,
        resolution.resolved,
        resolution.diagnostics,
        &program.pool,
        target_info,
    );
    check::check_signatures(&mut checker, program);
    check::check_bodies(&mut checker, program);
    checker.finish()
}

/// Runs ONLY the signature check phase, producing an initial TypeCheckResult.
#[must_use]
#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(resolution, program))]
pub fn check_signatures_only(
    resolution: ResolutionResult,
    program: &Program,
    target_info: TargetInfo,
) -> TypeCheckResult {
    let mut checker = TypeChecker::new(
        resolution.symbols,
        resolution.resolved,
        resolution.diagnostics,
        &program.pool,
        target_info,
    );
    check::check_signatures(&mut checker, program);
    checker.finish()
}

/// Runs ONLY the bodies check phase, given a TypeCheckResult from check_signatures_only.
///
/// Takes `signatures` by reference to avoid a full clone at the call site — only
/// the three fields consumed by `TypeChecker` are cloned individually.
#[must_use]
#[tracing::instrument(level = "trace", target = "arandu_typeck", skip(signatures, program))]
pub fn check_bodies_only(
    signatures: &TypeCheckResult,
    program: &Program,
    target_info: TargetInfo,
) -> TypeCheckResult {
    // PERF.5: Arc clone is O(1); the tables stay shared with `signatures`
    // until the first `Arc::make_mut` mutation inside the body check.
    let mut checker = TypeChecker::new(
        Arc::clone(&signatures.symbols),
        Arc::clone(&signatures.resolved),
        signatures.diagnostics.clone(),
        &program.pool,
        target_info,
    );
    checker.type_info = Arc::unwrap_or_clone(Arc::clone(&signatures.type_info));

    tracing::debug!(
        target: "arandu_typeck",
        before = ?checker.diagnostics,
        "check_bodies_only: entering body check"
    );
    check::check_bodies(&mut checker, program);
    tracing::debug!(
        target: "arandu_typeck",
        after = ?checker.diagnostics,
        "check_bodies_only: finished body check"
    );
    checker.finish()
}

pub use check::program_items::{
    body_item_symbols, check_func_body_only, check_item_body_only, check_non_func_bodies_only,
    free_func_symbols, item_source_span, primary_def_key,
};

// ── TypeChecker state ───────────────────────────────────────────────

pub struct TypeChecker<'a> {
    pub symbols: Arc<SymbolTable>,
    pub resolved: Arc<ResolvedNames>,
    pub ctx: TyCtx,
    pub type_info: TypeInfo,
    pub diagnostics: Vec<Diagnostic>,
    solved_constraints: Vec<solver::SolvedConstraint>,
    /// Scope for lowering type expressions inside the current function body.
    type_scope_id: Option<ScopeId>,
    current_owner_type: Option<SymbolId>,
    /// The item whose body is being checked: its closures are named after it
    /// and their offset in it, so editing another item never renames them.
    pub(crate) closure_owner: Option<ClosureOwner>,
    /// The path being called directly; any other path naming a function
    /// makes a function value.
    pub(crate) direct_callee: Option<ExprId>,
    pub pool: &'a AstPool,
    pub target_info: TargetInfo,
    pub current_observed_effects: arandu_middle::EffectFlags,
    /// Declared `@Effects(...)` on the function currently being checked, surfaced on `T102` holes.
    pub(crate) current_declared_effects: Option<arandu_middle::EffectFlags>,
    /// Call/expression sites that introduced each observed effect in the current function body.
    pub(crate) current_effect_sites: Vec<(arandu_middle::EffectFlags, arandu_middle::Span)>,
    pub literal_table: solver::LiteralTable,
    /// Concrete owner arguments during isolated instance checking. Source
    /// templates keep this empty; it never becomes exported declaration data.
    pub(crate) generic_substitution: arandu_middle::types::GenericSubst,
    /// Inference variables of the body being checked (S1).
    pub(crate) infer: infer::InferState,
    /// Expressions whose `String` value may be viewed as a `str`: call
    /// arguments and `let` initializers, where the value outlives the view.
    pub(crate) text_view_sites: rustc_hash::FxHashSet<ExprId>,
    /// Type annotation span for a direct literal initializer, used to attach a
    /// structured quick fix to T038 without changing `synth_expr` signatures.
    pub(crate) expected_type_span: Option<arandu_base::Span>,
    /// Unannotated `let res = ...` bindings of `Result` type in the current
    /// function; emitted as `W006` at function exit only if never consumed.
    pub(crate) pending_result_bindings: Vec<(arandu_middle::SymbolId, arandu_base::Span)>,
    /// Local symbols read as expressions in the current function (clears W006).
    pub(crate) consumed_result_bindings: rustc_hash::FxHashSet<arandu_middle::SymbolId>,
    /// Active dominating guard/condition facts (AST-level) surfaced on `T102` holes.
    pub(crate) active_flow_facts: Vec<smol_str::SmolStr>,
    /// Contract kind currently being type-checked (enables `.old`/`.new` rules).
    pub(crate) active_contract_kind: Option<arandu_parser::ContractKind>,
    /// True while checking a `@Spec` body, `ghost { ... }`, `ghost let` init,
    /// or contract clause (permits referencing `@Spec` functions & `ghost` bindings).
    pub(crate) in_ghost_context: bool,
}

/// Identity of the item that encloses a closure.
#[derive(Debug, Clone)]
pub(crate) struct ClosureOwner {
    /// Owner name escaped to `[A-Za-z0-9_]` injectively.
    pub name: smol_str::SmolStr,
    /// Byte offset where the owner item starts.
    pub start: u32,
    /// The owner's type parameters, which a closure capturing a value of
    /// generic type inherits (RFC 0032, L3).
    pub generics: Vec<crate::SymbolId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetInfo {
    pub pointer_width: u8,
}

impl TargetInfo {
    /// Maximum value representable by `uint` (fixed 32-bit unsigned, RFC 0023).
    #[must_use]
    pub const fn uint_max(&self) -> u128 {
        u32::MAX as u128
    }

    /// Minimum value representable by `int` (fixed 32-bit signed, RFC 0023).
    #[must_use]
    pub const fn int_min(&self) -> i128 {
        i32::MIN as i128
    }

    /// Maximum value representable by `int` (fixed 32-bit signed, RFC 0023).
    #[must_use]
    pub const fn int_max(&self) -> i128 {
        i32::MAX as i128
    }

    /// Maximum value representable by `usize` (native-unsigned pointer-width, RFC 0023).
    #[must_use]
    pub const fn usize_max(&self) -> u128 {
        match self.pointer_width {
            32 => u32::MAX as u128,
            64 => u64::MAX as u128,
            _ => u32::MAX as u128,
        }
    }

    /// Minimum value representable by `isize` (native-signed pointer-width, RFC 0023).
    #[must_use]
    pub const fn isize_min(&self) -> i128 {
        match self.pointer_width {
            32 => i32::MIN as i128,
            64 => i64::MIN as i128,
            _ => i32::MIN as i128,
        }
    }

    /// Maximum value representable by `isize` (native-signed pointer-width, RFC 0023).
    #[must_use]
    pub const fn isize_max(&self) -> i128 {
        match self.pointer_width {
            32 => i32::MAX as i128,
            64 => i64::MAX as i128,
            _ => i32::MAX as i128,
        }
    }
}

impl<'a> TypeChecker<'a> {
    #[must_use]
    pub fn new(
        symbols: impl Into<Arc<SymbolTable>>,
        resolved: impl Into<Arc<ResolvedNames>>,
        diagnostics: Vec<Diagnostic>,
        pool: &'a AstPool,
        target_info: TargetInfo,
    ) -> Self {
        Self::new_with_interner(
            symbols,
            resolved,
            diagnostics,
            pool,
            TypeInterner::new(),
            target_info,
        )
    }

    #[must_use]
    pub fn new_with_interner(
        symbols: impl Into<Arc<SymbolTable>>,
        resolved: impl Into<Arc<ResolvedNames>>,
        diagnostics: Vec<Diagnostic>,
        pool: &'a AstPool,
        type_interner: TypeInterner,
        target_info: TargetInfo,
    ) -> Self {
        Self {
            symbols: symbols.into(),
            resolved: resolved.into(),
            ctx: TyCtx::new(),
            type_info: {
                let mut info = TypeInfo::with_interner(type_interner);
                info.target_pointer_width = target_info.pointer_width;
                info.target_layout =
                    arandu_middle::DataLayout::ptr_width(if target_info.pointer_width == 32 {
                        4
                    } else {
                        8
                    });
                info
            },
            diagnostics,
            solved_constraints: Vec::new(),
            type_scope_id: None,
            current_owner_type: None,
            closure_owner: None,
            direct_callee: None,
            pool,
            target_info,
            current_observed_effects: arandu_middle::EffectFlags::NONE,
            current_declared_effects: None,
            current_effect_sites: Vec::new(),
            literal_table: solver::LiteralTable::new(),
            generic_substitution: arandu_middle::types::GenericSubst::new(),
            infer: infer::InferState::default(),
            text_view_sites: rustc_hash::FxHashSet::default(),
            expected_type_span: None,
            pending_result_bindings: Vec::new(),
            consumed_result_bindings: rustc_hash::FxHashSet::default(),
            active_flow_facts: Vec::new(),
            active_contract_kind: None,
            in_ghost_context: false,
        }
    }

    pub fn intern(&mut self, ty: ArType) -> TypeId {
        self.type_info.type_interner.intern(ty)
    }

    pub(crate) fn record_observed_effect(
        &mut self,
        eff: arandu_middle::EffectFlags,
        span: arandu_middle::Span,
    ) {
        if !eff.is_empty() {
            self.current_observed_effects = self.current_observed_effects.union(eff);
            self.current_effect_sites.push((eff, span));
        }
    }

    pub(crate) fn check_ghost_access(
        &mut self,
        symbol_id: arandu_middle::SymbolId,
        span: arandu_middle::Span,
    ) {
        if self.in_ghost_context {
            return;
        }
        if self.type_info.ghost_symbols.contains(&symbol_id) {
            let name = self
                .symbols
                .try_get(symbol_id)
                .map_or("ghost", |s| s.name.as_str())
                .to_string();
            self.diagnostics.push(
                Diagnostic::error(
                    crate::DiagCode::V007GhostValueInRuntime,
                    format!("ghost binding '{name}' cannot be used in runtime code"),
                    span,
                )
                .with_primary_label("ghost value referenced from runtime code")
                .with_hint("move this reference inside a contract clause, a `ghost { ... }` block, or a `@Spec` function"),
            );
        } else if self.type_info.spec_functions.contains(&symbol_id) {
            let name = self
                .symbols
                .try_get(symbol_id)
                .map_or("spec", |s| s.name.as_str())
                .to_string();
            self.diagnostics.push(
                Diagnostic::error(
                    crate::DiagCode::V007GhostValueInRuntime,
                    format!("@Spec function '{name}' cannot be called from runtime code"),
                    span,
                )
                .with_primary_label("specification-only function used in runtime code")
                .with_hint("call `@Spec` functions only inside contracts, `ghost` blocks, or other `@Spec` functions"),
            );
        }
    }

    /// Runs `f` with the type annotation span that governs a direct literal.
    /// Nested expressions clear it so a quick fix never rewrites an unrelated
    /// annotation for a literal inside a call or an aggregate.
    pub(crate) fn with_expected_type_span<T>(
        &mut self,
        span: Option<arandu_base::Span>,
        f: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = self.expected_type_span;
        self.expected_type_span = span;
        let result = f(self);
        self.expected_type_span = previous;
        result
    }

    #[must_use]
    pub fn resolve(&self, id: TypeId) -> ArType {
        self.type_info.type_interner.resolve(id)
    }

    #[must_use]
    pub fn is_result_type(&self, ty: &ArType) -> bool {
        types::is_result_type(ty, &self.type_info.type_interner)
    }

    #[must_use]
    pub fn result_ok_err(&self, ty: &ArType) -> Option<(ArType, ArType)> {
        types::result_ok_err(ty, &self.type_info.type_interner)
    }

    #[must_use]
    pub fn result_ok_err_ids(&self, id: TypeId) -> Option<(TypeId, TypeId)> {
        types::result_ok_err_id_fast(id, &self.type_info.type_interner)
    }

    #[must_use]
    pub fn try_ok_type(&self, ty: &ArType) -> Option<ArType> {
        types::try_ok_type(ty, &self.type_info.type_interner)
    }

    /// Propagation validates the error channel, independently of the success
    /// type inferred for the nearest function or isolated comptime block.
    fn can_propagate_try(&self, inner: &ArType, target: &ArType) -> bool {
        match (inner, target) {
            (ArType::Result(_, inner_err), ArType::Result(_, outer_err)) => {
                self.is_assignable_return_type(&self.resolve(*outer_err), &self.resolve(*inner_err))
            }
            (ArType::Option(_), ArType::Option(_)) => true,
            _ => false,
        }
    }

    #[must_use]
    pub fn is_err_type(&self, ty: &ArType) -> bool {
        types::is_err_type(ty, &self.type_info.type_interner)
    }

    #[must_use]
    pub fn unify_return_type(&self, expected: &ArType, actual: &ArType) -> bool {
        types::unify_return_type(expected, actual, &self.type_info.type_interner)
    }

    pub fn lower_type_expr_unexpanded(
        &mut self,
        expr_id: arandu_parser::TypeExprId,
        scope: ScopeId,
    ) -> ArType {
        check::validate_const_arguments(self, expr_id);
        let ctx = types::LowerCtx {
            pool: self.pool,
            symbols: &self.symbols,
            scope,
            resolved: &self.resolved,
        };
        let ty = crate::type_checker::types::lower::lower_type_expr_ctx(
            expr_id,
            &ctx,
            &mut self.type_info.type_interner,
        );
        // T2.1: `Vec<int>` expands to `Vec<int, GlobalAllocator>` when A has a default.
        let ty = if self.generic_substitution.is_empty() {
            ty
        } else {
            arandu_middle::types::substitute_type(
                &ty,
                &self.generic_substitution,
                &self.type_info.type_interner,
            )
        };
        types::expand_named_with_defaults(self, ty)
    }

    pub fn lower_type_expr(
        &mut self,
        expr_id: arandu_parser::TypeExprId,
        scope: ScopeId,
    ) -> ArType {
        let ty = self.lower_type_expr_unexpanded(expr_id, scope);
        types::expand_aliases(self, ty)
    }

    pub fn lower_result_type(
        &mut self,
        result: &arandu_parser::ResultType,
        scope: ScopeId,
    ) -> ArType {
        check::validate_const_result(self, result);
        let ctx = types::LowerCtx {
            pool: self.pool,
            symbols: &self.symbols,
            scope,
            resolved: &self.resolved,
        };
        let ty = crate::type_checker::types::lower::lower_result_type_ctx(
            result,
            &ctx,
            &mut self.type_info.type_interner,
        );
        // T2.1: expand trailing defaults on Named return types (`Vec<T>` → `Vec<T, Adef>`).
        let ty = if self.generic_substitution.is_empty() {
            ty
        } else {
            arandu_middle::types::substitute_type(
                &ty,
                &self.generic_substitution,
                &self.type_info.type_interner,
            )
        };
        let ty = types::expand_named_with_defaults(self, ty);
        types::expand_aliases(self, ty)
    }

    pub fn lower_named_type(
        &mut self,
        span: arandu_lexer::Span,
        name: &arandu_parser::TypeName,
        args: &[arandu_parser::TypeExprId],
        scope: ScopeId,
    ) -> ArType {
        let ctx = types::LowerCtx {
            pool: self.pool,
            symbols: &self.symbols,
            scope,
            resolved: &self.resolved,
        };
        let ty = types::lower_named_type(span, name, args, &ctx, &mut self.type_info.type_interner);
        let ty = if self.generic_substitution.is_empty() {
            ty
        } else {
            arandu_middle::types::substitute_type(
                &ty,
                &self.generic_substitution,
                &self.type_info.type_interner,
            )
        };
        let ty = types::expand_named_with_defaults(self, ty);
        types::expand_aliases(self, ty)
    }

    /// Scope used when lowering type expressions in the current context.
    #[must_use]
    pub(crate) fn type_scope(&self) -> ScopeId {
        self.type_scope_id
            .unwrap_or_else(|| self.symbols.global_scope())
    }
}

pub enum ArTypeOrId {
    Type(ArType),
    Id(TypeId),
}

impl From<ArType> for ArTypeOrId {
    fn from(t: ArType) -> Self {
        ArTypeOrId::Type(t)
    }
}

impl From<TypeId> for ArTypeOrId {
    fn from(id: TypeId) -> Self {
        ArTypeOrId::Id(id)
    }
}

impl TypeChecker<'_> {
    /// Add a type constraint failure. The solver records the structured
    /// constraint, renders the flow-based error message and pushes it to
    /// the diagnostics list.
    pub fn add_constraint(
        &mut self,
        expected: impl Into<ArTypeOrId>,
        found: impl Into<ArTypeOrId>,
        origin: ConstraintOrigin,
    ) {
        let expected = match expected.into() {
            ArTypeOrId::Type(t) => t,
            ArTypeOrId::Id(id) => self.resolve(id),
        };
        let found = match found.into() {
            ArTypeOrId::Type(t) => t,
            ArTypeOrId::Id(id) => self.resolve(id),
        };
        solver::fail_constraint(
            self,
            Constraint {
                expected,
                found,
                is_subtype: false,
                origin,
            },
        );
    }

    pub(crate) fn check_field_visibility(
        &mut self,
        owner: SymbolId,
        field: &str,
        span: arandu_lexer::Span,
    ) {
        if self
            .type_info
            .struct_fields
            .get(&owner)
            .and_then(|fields| fields.get(field))
            .and_then(|field| field.symbol)
            .is_some_and(|field| self.type_info.private_fields.contains(&field))
            && self.current_owner_type != Some(owner)
        {
            self.diagnostics.push(arandu_middle::Diagnostic::error(
                arandu_middle::DiagCode::T041PrivateFieldAccess,
                format!("field '{field}' is private to its struct"),
                span,
            ));
        }
    }

    pub(crate) fn check_private_field_update(&mut self, owner: SymbolId, span: arandu_lexer::Span) {
        if self.current_owner_type != Some(owner)
            && let Some(field) = self
                .type_info
                .struct_fields
                .iter()
                .find(|(struct_id, _)| **struct_id == owner)
                .and_then(|(_, fields)| {
                    fields.iter().find(|field| {
                        field
                            .symbol
                            .is_some_and(|symbol| self.type_info.private_fields.contains(&symbol))
                    })
                })
        {
            self.diagnostics.push(arandu_middle::Diagnostic::error(
                arandu_middle::DiagCode::T041PrivateFieldAccess,
                format!(
                    "cannot use struct update syntax while field '{}' is private",
                    field.name
                ),
                span,
            ));
        }
    }

    pub fn add_subtype_constraint(
        &mut self,
        expected: impl Into<ArTypeOrId>,
        found: impl Into<ArTypeOrId>,
        origin: ConstraintOrigin,
    ) {
        let expected = match expected.into() {
            ArTypeOrId::Type(t) => t,
            ArTypeOrId::Id(id) => self.resolve(id),
        };
        let found = match found.into() {
            ArTypeOrId::Type(t) => t,
            ArTypeOrId::Id(id) => self.resolve(id),
        };
        solver::fail_constraint(
            self,
            Constraint {
                expected,
                found,
                is_subtype: true,
                origin,
            },
        );
    }

    pub(crate) fn record_expr_type(&mut self, expr: ExprId, id: TypeId) {
        self.type_info.demand_type(id, self.pool.expr_span(expr));
        self.type_info.record_expr_type(expr, id);
    }

    pub(crate) fn record_decl_type(&mut self, symbol: SymbolId, id: TypeId) {
        self.type_info.record_decl_type(symbol, id);
    }

    #[must_use]
    pub(crate) fn expr_type_id(&self, expr: ExprId) -> Option<TypeId> {
        self.type_info.expr_type_id(expr)
    }

    #[must_use]
    pub(crate) fn decl_type(&self, symbol: SymbolId) -> Option<ArType> {
        self.type_info.decl_type(symbol)
    }

    #[must_use]
    pub(crate) fn decl_type_id(&self, symbol: SymbolId) -> Option<TypeId> {
        self.type_info.decl_type_id(symbol)
    }

    pub(crate) fn unify_ids(&self, a: TypeId, b: TypeId) -> bool {
        if a == b {
            return true;
        }
        let a_ty = self.type_info.resolve_type_id(a);
        let b_ty = self.type_info.resolve_type_id(b);
        types::unify(&a_ty, &b_ty, &self.type_info.type_interner)
    }

    pub(crate) fn is_assignable(&self, actual: TypeId, expected: TypeId) -> bool {
        if actual == expected {
            return true;
        }
        let actual_ty = self.type_info.resolve_type_id(actual);
        let expected_ty = self.type_info.resolve_type_id(expected);
        types::is_assignable(&actual_ty, &expected_ty, &self.type_info.type_interner)
    }

    pub(crate) fn is_assignable_return_type(&self, expected: &ArType, actual: &ArType) -> bool {
        types::is_assignable_return_type(expected, actual, &self.type_info.type_interner)
    }

    #[must_use]
    pub fn finish(mut self) -> TypeCheckResult {
        // Every body writes its variables back when it ends; a path that
        // created one outside a body must not let it reach a later phase.
        if self.type_info.type_interner.has_infer_vars() {
            self.write_back_inference();
        }
        TypeCheckResult {
            symbols: self.symbols,
            resolved: self.resolved,
            type_info: Arc::new(self.type_info),
            diagnostics: self.diagnostics,
        }
    }
}

#[cfg(test)]
mod tests;
