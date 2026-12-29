//! C code emitter for the Arandu backend.
//!
//! [`CEmitter`] takes a fully optimized [`AmirProgram`] and produces a
//! single self-contained C translation unit as a `String`. The generated
//! code relies on GCC/Clang GNU extensions (statement expressions `({ })`)
//! and is not standard C99.

use std::fmt::Write;

use arandu_middle::SymbolTable;
use arandu_middle::amir::{AmirFunc, AmirProgram};
use arandu_middle::layout::{LayoutEngine, StructLayoutProvider};
use arandu_middle::types::{ArType, TypeInterner};
use arandu_middle::{DiagCode, Diagnostic, Span};

mod atomic;
mod constant_data;
pub mod decl;
pub mod expr;
mod expression_plan;
pub mod format;
pub mod func;
mod reachability;
mod rotations;
pub mod runtime;
mod simd;
pub mod stmt;
mod structurer;
mod temp_slots;

pub(super) fn sanitize_c_ident(name: &str) -> String {
    match name {
        "stdin" => return "ar_stdin".to_string(),
        "stdout" => return "ar_stdout".to_string(),
        "stderr" => return "ar_stderr".to_string(),
        "write" => return "ar_write".to_string(),
        "read" => return "ar_read".to_string(),
        "close" => return "ar_close".to_string(),
        "open" => return "ar_open".to_string(),
        "remove" => return "ar_remove".to_string(),
        "rename" => return "ar_rename".to_string(),
        "abort" => return "ar_abort".to_string(),
        "exit" => return "ar_exit".to_string(),
        "free" => return "ar_user_free".to_string(),
        "alloc" => return "ar_user_alloc".to_string(),
        _ => {}
    }
    sanitize_c_chars(name)
}

/// Maps an Arandu path to C identifier characters (`.` becomes `__`).
fn sanitize_c_chars(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if c == '.' {
            out.push_str("__");
        } else {
            out.push('_');
        }
    }
    out
}

/// Definitions no other translation unit may name: private or module-local
/// functions of a program with `main`. Linker roots keep their names, as in
/// `live_functions`: `public`/`internal` API, `@Export`, tooling entrypoints
/// (`@Test`/`@Benchmark` shims link to them) and every function of a library
/// without `main`, whose hosts may look up any definition.
fn internal_functions(
    program: &AmirProgram,
    symbols: &SymbolTable,
) -> rustc_hash::FxHashSet<arandu_middle::SymbolId> {
    let is_main = |function: &arandu_middle::amir::AmirFunc| {
        symbols
            .try_get(function.symbol)
            .is_some_and(|symbol| symbols.host_func_name(symbol) == "main")
    };
    if !program.funcs.iter().any(is_main) {
        return rustc_hash::FxHashSet::default();
    }
    program
        .funcs
        .iter()
        .filter(|function| !is_main(function))
        .filter(|function| {
            symbols.try_get(function.symbol).is_some_and(|symbol| {
                matches!(
                    symbol.visibility,
                    arandu_middle::Visibility::Private | arandu_middle::Visibility::Module
                ) && !symbols.is_exported(function.symbol)
                    && !symbols.tooling_entrypoints.contains(&function.symbol)
            })
        })
        .map(|function| function.symbol)
        .collect()
}

/// Emits a full C translation unit from an [`AmirProgram`].
///
/// The emitter is single-use: construct it with [`CEmitter::new`] and call
/// [`CEmitter::emit`] once to obtain the generated source as a `String`.
pub struct CEmitter<'a> {
    pub(super) program: &'a AmirProgram,
    pub(super) symbols: &'a SymbolTable,
    pub(super) layout: &'a LayoutEngine,
    pub(super) provider: &'a dyn StructLayoutProvider,
    pub(super) interner: &'a TypeInterner,
    pub(super) output: String,
    pub(super) emitted_types: rustc_hash::FxHashSet<String>,
    /// A3.3: unique id for `__ar_co_N` stack payload locals (multi-stmt).
    pub(super) co_stack_slot: u32,
    pub(super) integer_concat_temps: Vec<Option<arandu_codegen::string_interp::IntegerStringKind>>,
    pub(super) temp_slots: Vec<usize>,
    pub(super) live_functions: rustc_hash::FxHashSet<arandu_middle::SymbolId>,
    pub(super) rotations: Vec<Option<rotations::Rotation>>,
    pub(super) rotation_elided: Vec<bool>,
    /// Statements that write the address of each static data object into
    /// the pointer words of the objects that reach it, run first in `main`.
    pub(super) static_relocations: Vec<String>,
    pub(super) arena_runtime: bool,
    pub(super) task_arena_runtime: bool,
    pub(super) expression_candidates: Vec<bool>,
    pub(super) temp_expressions: Vec<Option<String>>,
    pub(super) static_sources:
        rustc_hash::FxHashMap<(arandu_middle::SymbolId, arandu_middle::amir::InstrId), usize>,
    pub(super) current_initializer: Option<arandu_middle::amir::InstrId>,
    pub(super) error: Option<Diagnostic>,
    /// Private definitions of an executable program. They get a reserved
    /// `ar__` prefix and internal linkage; see [`internal_functions`].
    pub(super) defined_functions: rustc_hash::FxHashSet<arandu_middle::SymbolId>,
    /// Optional rich type context for properties beyond struct layout (e.g. variadics, cold).
    pub(super) type_context: Option<&'a dyn arandu_middle::type_context::CodegenTypeContext>,
    /// Optional interprocedural alias/memory metadata for `AR_RESTRICT`/`AR_PURE`/`AR_CONST`.
    pub(super) alias_metadata: Option<&'a arandu_middle::alias_metadata::ProgramAliasMetadata>,
    pub(super) c_style: crate::CStyle,
    pub(super) local_names: Vec<String>,
    pub(super) copy_ro_counter: usize,
}

impl<'a> CEmitter<'a> {
    /// Creates a new `CEmitter` bound to the given program and type metadata.
    pub fn new(
        program: &'a AmirProgram,
        symbols: &'a SymbolTable,
        layout: &'a LayoutEngine,
        provider: &'a dyn StructLayoutProvider,
        interner: &'a TypeInterner,
    ) -> Self {
        Self {
            program,
            symbols,
            layout,
            provider,
            interner,
            output: String::new(),
            emitted_types: rustc_hash::FxHashSet::default(),
            co_stack_slot: 0,
            integer_concat_temps: Vec::new(),
            temp_slots: Vec::new(),
            live_functions: reachability::live_functions(program, symbols, interner, provider),
            rotations: Vec::new(),
            rotation_elided: Vec::new(),
            static_relocations: Vec::new(),
            arena_runtime: false,
            task_arena_runtime: false,
            expression_candidates: Vec::new(),
            temp_expressions: Vec::new(),
            static_sources: rustc_hash::FxHashMap::default(),
            current_initializer: None,
            error: None,
            defined_functions: internal_functions(program, symbols),
            type_context: None,
            alias_metadata: None,
            c_style: crate::CStyle::Flat,
            local_names: Vec::new(),
            copy_ro_counter: 0,
        }
    }

    /// Selects [`crate::CStyle::Flat`] or [`crate::CStyle::Pretty`] output formatting.
    #[must_use]
    pub fn with_style(mut self, style: crate::CStyle) -> Self {
        self.c_style = style;
        self
    }

    /// Attaches a full [`CodegenTypeContext`](arandu_middle::type_context::CodegenTypeContext) so C emission can inspect contract flags
    /// such as variadic `extern "C"` declarations and `@Cold` annotations.
    #[must_use]
    pub fn with_type_context(
        mut self,
        type_context: &'a dyn arandu_middle::type_context::CodegenTypeContext,
    ) -> Self {
        self.type_context = Some(type_context);
        self
    }

    /// Attaches interprocedural [`ProgramAliasMetadata`](arandu_middle::alias_metadata::ProgramAliasMetadata)
    /// so C emission annotates safe functions/pointers with `AR_CONST`, `AR_PURE`, and `AR_RESTRICT`.
    #[must_use]
    pub fn with_alias_metadata(
        mut self,
        alias_metadata: &'a arandu_middle::alias_metadata::ProgramAliasMetadata,
    ) -> Self {
        self.alias_metadata = Some(alias_metadata);
        self
    }

    /// Whether a defined function is private to this translation unit.
    pub(super) fn is_internal_function(&self, symbol: arandu_middle::SymbolId) -> bool {
        self.defined_functions.contains(&symbol)
    }

    /// C name of a function symbol. Internal functions are namespaced like
    /// Nim/Zig output (`ar__<module path>_<name>`), so user names such as
    /// `sqrt` or `write` cannot collide with libc declarations; imports and
    /// `@Export`s keep the linker name the user or host chose.
    pub(super) fn c_function_name(&self, symbol: arandu_middle::SymbolId) -> String {
        let host = self.symbols.host_func_name(self.symbols.get(symbol));
        if self.is_internal_function(symbol) {
            format!("ar__{}", sanitize_c_chars(host))
        } else if self.symbols.is_exported(symbol) {
            host.to_string()
        } else {
            sanitize_c_ident(host)
        }
    }

    /// `static ` for internal functions, nothing for linker-visible ones.
    pub(super) fn c_function_linkage(&self, symbol: arandu_middle::SymbolId) -> &'static str {
        if self.is_internal_function(symbol) {
            "static "
        } else {
            ""
        }
    }

    /// Next `__ar_co_N` id for stack-first CoroutineReady multi-stmt emission.
    #[inline]
    pub(super) fn next_co_stack_slot(&mut self) -> u32 {
        let n = self.co_stack_slot;
        self.co_stack_slot = self.co_stack_slot.saturating_add(1);
        n
    }

    /// Resolve an AMIR temp's dense `TypeId` (DoD — no `ArType` on the IR).
    #[inline]
    pub(super) fn temp_ty(&self, func: &AmirFunc, t: arandu_middle::amir::TempId) -> ArType {
        self.interner.resolve(func.temps[t.as_usize()].ty)
    }

    #[inline]
    pub(super) fn local_ty(&self, func: &AmirFunc, local: arandu_middle::amir::LocalId) -> ArType {
        self.interner.resolve(func.locals[local.as_usize()].ty)
    }

    /// `ref str -> str` auto-deref admitted by `unify::is_assignable`: the
    /// reference points at a `{ data, len }` descriptor (Cranelift loads it in
    /// `translate_str_operand`), so C must dereference the `ArStr*`.
    pub(super) fn is_str_ref_to_str(&self, source: &ArType, dest: &ArType) -> bool {
        use arandu_middle::types::Primitive;
        matches!(dest, ArType::Primitive(Primitive::Str))
            && matches!(
                source,
                ArType::Ptr(inner) | ArType::Ref(inner) | ArType::RefMut(inner)
                    if matches!(self.interner.resolve(*inner), ArType::Primitive(Primitive::Str))
            )
    }

    #[inline]
    pub(super) fn operand_ty(
        &self,
        func: &AmirFunc,
        op: &arandu_middle::amir::AmirOperand,
    ) -> ArType {
        match op {
            arandu_middle::amir::AmirOperand::Copy(t)
            | arandu_middle::amir::AmirOperand::Move(t) => self.temp_ty(func, *t),
            arandu_middle::amir::AmirOperand::Constant(c) => match c {
                arandu_middle::amir::AmirConstant::Pool(id) => {
                    match self.program.literal_pool.get(*id) {
                        // Byte blobs share the `str` fat-pointer ABI (data + length).
                        arandu_middle::literal_pool::AmirLiteralEntry::Str(_)
                        | arandu_middle::literal_pool::AmirLiteralEntry::Bytes(_) => {
                            ArType::Primitive(arandu_middle::types::Primitive::Str)
                        }
                        arandu_middle::literal_pool::AmirLiteralEntry::Int(_) => {
                            ArType::Primitive(arandu_middle::types::Primitive::Int)
                        }
                        arandu_middle::literal_pool::AmirLiteralEntry::Float(_) => {
                            ArType::Primitive(arandu_middle::types::Primitive::Float)
                        }
                        arandu_middle::literal_pool::AmirLiteralEntry::FloatBits(value) => {
                            ArType::Primitive(value.ty().primitive())
                        }
                        arandu_middle::literal_pool::AmirLiteralEntry::Char(_) => {
                            ArType::Primitive(arandu_middle::types::Primitive::Char)
                        }
                    }
                }
                arandu_middle::amir::AmirConstant::Bool(_) => {
                    ArType::Primitive(arandu_middle::types::Primitive::Bool)
                }
                arandu_middle::amir::AmirConstant::Nil => ArType::Void,
            },
            _ => ArType::Error,
        }
    }

    /// Resolve a field through the concrete arguments of a named type.
    ///
    /// Layout already substitutes generic parameters, so code generation must
    /// do the same when it chooses the C lvalue type.  Returning the template
    /// field (`T*`) for `Vec<int>` produces a translation unit whose temporary
    /// declarations and field accesses disagree.
    pub(super) fn instantiated_field_ty(&self, named_ty: &ArType, field_name: &str) -> ArType {
        arandu_middle::layout::instantiated_field_type(
            named_ty,
            field_name,
            self.interner,
            self.provider,
        )
        .map_or(ArType::Error, |id| self.interner.resolve(id))
    }

    pub(super) fn record_codegen_ice(&mut self, func: &AmirFunc, message: impl Into<String>) {
        if self.error.is_none() {
            let span = func
                .temps
                .first()
                .map(|temp| temp.span)
                .or_else(|| func.locals.first().map(|local| local.span))
                .unwrap_or_else(|| Span::new(func.symbol.file_id, 0, 0));
            self.error = Some(Diagnostic::ice(DiagCode::ICEGEN001, message, span));
        }
    }

    #[track_caller]
    pub(super) fn checked_layout(&mut self, ty: &ArType) -> arandu_middle::layout::TypeLayout {
        match self.layout.layout_of_type(ty, self.interner, self.provider) {
            Ok(layout) => layout,
            Err(error) => {
                if self.error.is_none() {
                    self.error = Some(
                        Diagnostic::ice(
                            DiagCode::ICEGEN001,
                            format!(
                                "C code generation rejected the layout of '{}': {error}",
                                ty.display(self.symbols, self.interner)
                            ),
                            Span::new(0, 0, 0),
                        )
                        .with_note(format!(
                            "layout consumer: {}",
                            std::panic::Location::caller()
                        )),
                    );
                }
                arandu_middle::layout::TypeLayout::simple(0, 1)
            }
        }
    }

    /// Emits all type definitions, string literal globals, and function bodies,
    /// then returns the complete C source as a `String`.
    pub fn emit(mut self) -> Result<String, Diagnostic> {
        let needs_str = self.program_uses_str();
        let needs_println = self.program_uses_println();
        let needs_eprint = self.program_uses_eprint();
        let needs_print = self.program_uses_print();
        // I/O prelude functions require the ArStr runtime even without literals.
        let needs_str = needs_str || needs_println || needs_print || needs_eprint;
        self.emit_headers(needs_str);
        self.emit_static_sources();
        self.emit_mutable_statics();
        if needs_str {
            self.emit_str_literals();
        }
        if needs_println {
            self.emit_prelude_println();
        }
        if needs_eprint {
            self.emit_prelude_eprint();
        }
        if needs_print {
            self.emit_prelude_print();
        }

        for func in &self.program.funcs {
            if !self.live_functions.contains(&func.symbol) {
                continue;
            }
            let ret = self.interner.resolve(func.return_type);
            self.ensure_type_emitted(&ret);
            for local in &func.locals {
                let ty = self.interner.resolve(local.ty);
                self.ensure_type_emitted(&ty);
            }
            for temp in &func.temps {
                let ty = self.interner.resolve(temp.ty);
                self.ensure_type_emitted(&ty);
            }
            self.emit_func_decl(func);
            if let Some(error) = self.error.take() {
                return Err(error.with_note(format!(
                    "while emitting function '{}'",
                    self.symbols.get(func.symbol).name
                )));
            }
        }
        let mut referenced = rustc_hash::FxHashSet::default();
        let mut remember = |operand: &arandu_middle::amir::AmirOperand| {
            if let arandu_middle::amir::AmirOperand::FunctionRef(symbol) = operand {
                referenced.insert(*symbol);
            }
        };
        for function in &self.program.funcs {
            if !self.live_functions.contains(&function.symbol) {
                continue;
            }
            for statement in function.stmts.payloads.iter() {
                arandu_middle::amir::visit::for_each_stmt_operand(statement, &mut remember);
            }
            for block in &function.blocks {
                arandu_middle::amir::visit::for_each_terminator_operand(
                    &block.terminator,
                    &mut remember,
                );
            }
        }
        for (symbol, (params, ret)) in &self.program.extern_funcs {
            // Header metadata also contains unused generic extern templates.
            // Emit only declarations referenced by the actual AMIR program;
            // opaque template parameters do not have a concrete C layout.
            if !referenced.contains(symbol) {
                continue;
            }
            if self.inlined_mem_intrinsic(*symbol).is_some() {
                continue;
            }
            let name = sanitize_c_ident(&self.symbols.get(*symbol).name);
            // Provided as static helpers in this TU (path + pure-buffer alloc).
            if matches!(
                name.as_str(),
                "ar_path_is_absolute"
                    | "ar_path_is_empty"
                    | "ar_path_join"
                    | "ar_path_join_owned"
                    | "ar_path_file_name"
                    | "ar_vec_malloc"
                    | "ar_vec_buf_free"
                    | "ar_vec_realloc"
                    | "ar_str_concat"
                    | "ar_str_split_last"
                    | "ar_string_push_str"
                    | "exists"
                    | "ar_fs_open"
                    | "ar_fs_read"
                    | "ar_fs_write"
                    | "ar_fs_close"
                    | "ar_fs_dir_open"
                    | "ar_fs_dir_openat"
                    | "ar_fs_openat"
                    | "ar_fs_openat_append"
                    | "ar_fs_mkdirat"
                    | "ar_fs_unlinkat"
                    | "ar_fs_read_all"
                    | "ar_fs_readdir"
                    | "ar_net_udp_bind"
                    | "ar_net_udp_send_to"
                    | "ar_net_udp_recv_from"
                    | "ar_net_udp_close"
                    | "ar_net_dns_resolve"
                    | "ar_env_args_len"
                    | "ar_env_arg"
                    | "ar_env_var_is_set"
                    | "ar_time_monotonic_ns"
                    | "ar_process_exit"
                    | "ar_rt_block_on_i64"
                    | "ar_rt_spawn_i64"
                    | "ar_rt_join_i64"
                    | "ar_rt_cancel_i64"
                    | "ar_rt_native_thread_spawn"
                    | "ar_rt_native_thread_join"
                    | "ar_rt_native_thread_panicked_sentinel"
                    | "ar_rt_native_thread_is_finished"
                    | "ar_rt_native_thread_drop"
                    | "ar_rt_thread_sleep_ms"
                    | "ar_rt_thread_yield"
                    | "ar_rt_thread_park"
                    | "ar_rt_thread_park_timeout"
                    | "ar_rt_thread_unpark"
                    | "ar_rt_thread_current_id"
                    | "ar_rt_condvar_wait"
                    | "ar_rt_condvar_wait_timeout"
                    | "ar_rt_condvar_notify_one"
                    | "ar_rt_condvar_notify_all"
                    | "ar_rt_get_entropy"
                    | "ar_rt_parallel_fold_run"
                    | "ar_rt_copy_value"
                    | "ar_rt_alloc_aligned"
                    | "ar_rt_free_aligned"
                    | "ar_rt_realloc_aligned"
                    | "ar_rt_cpu_has_feature"
                    | "io__eprint"
                    | "eprint"
            ) || name.ends_with("__ar_rt_copy_value")
                || name.ends_with("__ar_rt_native_thread_spawn")
                || name.ends_with("__ar_rt_native_thread_join")
                || name.ends_with("__ar_rt_native_thread_panicked_sentinel")
                || name.ends_with("__ar_rt_native_thread_is_finished")
                || name.ends_with("__ar_rt_native_thread_drop")
                || name.ends_with("__ar_rt_alloc_aligned")
                || name.ends_with("__ar_rt_free_aligned")
                || name.ends_with("__ar_rt_realloc_aligned")
                || name.ends_with("__ar_rt_cpu_has_feature")
                || name.ends_with("__ar_rt_parallel_fold_run")
                || name.ends_with("__ar_rt_condvar_wait")
                || name.ends_with("__ar_rt_condvar_wait_timeout")
                || name.ends_with("__ar_rt_condvar_notify_one")
                || name.ends_with("__ar_rt_condvar_notify_all")
                || name.ends_with("__ar_rt_get_entropy")
                || name.ends_with("__ar_rt_thread_sleep_ms")
                || name.ends_with("__ar_rt_thread_yield")
                || name.ends_with("__ar_rt_thread_park")
                || name.ends_with("__ar_rt_thread_park_timeout")
                || name.ends_with("__ar_rt_thread_unpark")
                || name.ends_with("__ar_rt_thread_current_id")
            {
                continue;
            }
            self.ensure_type_emitted(ret);
            let is_variadic = self
                .type_context
                .is_some_and(|ctx| ctx.is_variadic_function(*symbol));
            let fixed_params = if is_variadic && !params.is_empty() {
                &params[..params.len() - 1]
            } else {
                params.as_slice()
            };
            for param in fixed_params {
                self.ensure_type_emitted(param);
            }
            if let Some(error) = self.error.take() {
                return Err(
                    error.with_note(format!("while emitting external declaration '{name}'"))
                );
            }
            let ret_str = self.format_type(ret);
            let _ = write!(&mut self.output, "{} {}(", ret_str, name);
            let mut emitted = false;
            for param in fixed_params.iter().filter(|param| {
                !matches!(
                    param,
                    arandu_middle::types::ArType::Void | arandu_middle::types::ArType::Never
                )
            }) {
                if emitted {
                    let _ = write!(&mut self.output, ", ");
                }
                let ty_str = self.format_type(param);
                let _ = write!(&mut self.output, "{}", ty_str);
                emitted = true;
            }
            if is_variadic {
                if emitted {
                    let _ = write!(&mut self.output, ", ...");
                } else {
                    let _ = write!(&mut self.output, "...");
                }
            } else if !emitted {
                let _ = write!(&mut self.output, "void");
            }
            let _ = writeln!(&mut self.output, ");");
        }
        self.emit_gen_drop_glues();
        for func in &self.program.funcs {
            if !self.live_functions.contains(&func.symbol) {
                continue;
            }
            self.emit_func(func);
        }
        match self.error {
            Some(error) => Err(error),
            None => Ok(self.output),
        }
    }
}

/// `ar_trap("panic: <message>\n")`: prints the failed check, then traps.
/// `ContractViolationQuick` traps immediately via `AR_ABORT()` with no stderr output.
pub(crate) fn trap_call(kind: arandu_middle::amir::TrapKind) -> String {
    if kind == arandu_middle::amir::TrapKind::ContractViolationQuick {
        "AR_ABORT()".to_owned()
    } else {
        format!("ar_trap({:?})", kind.report())
    }
}

#[cfg(test)]
mod trap_tests {
    #[test]
    fn contract_violation_emits_expected_trap_call() {
        assert_eq!(
            super::trap_call(arandu_middle::amir::TrapKind::ContractViolation),
            "ar_trap(\"panic: contract violation\\n\")"
        );
    }
}
