//! Presentation, type rendering, and symbol resolution helpers for IDE queries.
//!
//! Editor-agnostic: no `lsp_types` here. The LSP adapter maps these to protocol
//! types; the wasm bridge serializes them directly.

use arandu_middle::docs::clean_doc_lines;
use arandu_middle::types::ArType;
use arandu_middle::{NodeKey, Symbol, SymbolId, SymbolKind};
use arandu_query::{AnalysisSnapshot, SourceFile};
use arandu_typeck::TypeCheckResult;
use rustc_hash::FxHashMap;

/// Type-check the file (composed P1/P2 view).
///
/// Invalid buffers are common at completion time (a trailing `.` or `:` is a
/// syntax error), so when the strict parse fails this analyzes the recovering
/// AST instead of returning an empty symbol table. Compiler queries are
/// untouched: only the IDE path recovers.
#[must_use]
pub fn typecheck(
    snap: &AnalysisSnapshot,
    source: SourceFile,
) -> arandu_query::db::HashEq<TypeCheckResult> {
    if arandu_query::passes::parse(&snap.db, source).is_err() {
        arandu_query::passes::ide_type_check(&snap.db, source).clone()
    } else {
        arandu_query::passes::type_check(&snap.db, source).clone()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParameterPresentation {
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolPresentation {
    pub signature: String,
    pub capabilities: Vec<String>,
    pub contracts: Vec<String>,
    pub documentation: Option<String>,
    pub parameters: Vec<ParameterPresentation>,
}

impl SymbolPresentation {
    /// Renders doc comment and contract clauses together in a single shared
    /// Markdown format for hover, signature help, and completion.
    #[must_use]
    pub fn documentation_with_contracts(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.contracts.is_empty() {
            parts.push(format!(
                "**Contracts**\n```arandu\n{}\n```",
                self.contracts.join("\n")
            ));
        }
        if let Some(doc) = &self.documentation {
            parts.push(doc.clone());
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }
}

pub fn display_type(tc: &TypeCheckResult, ty: &ArType) -> String {
    ty.display(&tc.symbols, &tc.type_info.type_interner)
}

/// Render a named function signature and its parameter labels.
///
/// Shared by hover, completion and signature help so an interface method shows
/// the same `func name(param: ty): ret` as a declared function.
#[must_use]
pub fn signature_named(
    tc: &TypeCheckResult,
    name: &str,
    ty: &ArType,
    parameter_names: &[String],
) -> Option<(String, Vec<ParameterPresentation>)> {
    let ArType::Func(param_types, return_type) = ty else {
        return None;
    };
    let param_types_vec = tc.type_info.type_interner.type_args(*param_types);
    let labels: Vec<_> = param_types_vec
        .iter()
        .enumerate()
        .map(|(index, type_id)| {
            let ty = tc.type_info.type_interner.resolve(*type_id);
            let ty = display_type(tc, &ty);
            parameter_names
                .get(index)
                .filter(|name| !name.is_empty())
                .map_or_else(|| ty.clone(), |param| format!("{param}: {ty}"))
        })
        .collect();
    let return_ty = tc.type_info.type_interner.resolve(*return_type);
    let return_suffix = if matches!(return_ty, ArType::Void) {
        String::new()
    } else {
        format!(": {}", display_type(tc, &return_ty))
    };
    Some((
        format!("func {name}({}){return_suffix}", labels.join(", ")),
        labels
            .into_iter()
            .map(|label| ParameterPresentation { label })
            .collect(),
    ))
}

pub fn symbol_presentation(
    snap: &AnalysisSnapshot,
    source: SourceFile,
    tc: &TypeCheckResult,
    symbol: &Symbol,
) -> SymbolPresentation {
    let ty = tc.type_info.decl_type(symbol.id);
    let parameter_names = function_parameter_names(snap, source, symbol);
    let (signature, parameters) = match ty.as_ref() {
        Some(ty) => {
            signature_named(tc, symbol.name.as_str(), ty, &parameter_names).unwrap_or_else(|| {
                let prefix = match symbol.kind {
                    SymbolKind::Const => "const",
                    SymbolKind::Field => "field",
                    SymbolKind::Param => "param",
                    SymbolKind::Local => "let",
                    SymbolKind::StaticMut => "static mut",
                    _ => "type",
                };
                (
                    format!("{prefix} {}: {}", symbol.name, display_type(tc, ty)),
                    Vec::new(),
                )
            })
        }
        None => (
            format!("{} {}", symbol_kind_name(symbol.kind), symbol.name),
            Vec::new(),
        ),
    };
    let capabilities = nominal_capabilities(tc, symbol);
    let contracts = symbol_contracts(snap, source, symbol);
    SymbolPresentation {
        signature,
        capabilities,
        contracts,
        documentation: symbol_documentation(snap, source, symbol),
        parameters,
    }
}

fn nominal_capabilities(tc: &TypeCheckResult, symbol: &Symbol) -> Vec<String> {
    if !matches!(symbol.kind, SymbolKind::Struct | SymbolKind::Enum) {
        return Vec::new();
    }
    if tc.type_info.non_copy_types.contains(&symbol.id) {
        return vec!["Move (@NoCopy)".to_string()];
    }
    if tc.type_info.destructors.contains_key(&symbol.id) {
        return vec!["Move (@Destructor)".to_string()];
    }
    if tc
        .type_info
        .generic_params
        .get(&symbol.id)
        .is_none_or(|params| params.is_empty())
    {
        let ty_id = tc.type_info.type_interner.intern(ArType::named(
            symbol.id,
            &[],
            &tc.type_info.type_interner,
        ));
        if tc.type_info.is_copy(ty_id) {
            vec!["Copy".to_string()]
        } else {
            vec!["Move".to_string()]
        }
    } else {
        Vec::new()
    }
}

pub fn symbol_kind_name(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Func | SymbolKind::AssociatedFunc | SymbolKind::ExternFunc => "func",
        SymbolKind::Struct => "struct",
        SymbolKind::Enum => "enum",
        SymbolKind::Interface => "interface",
        SymbolKind::TypeAlias => "type",
        SymbolKind::EnumVariant => "variant",
        SymbolKind::Module => "module",
        SymbolKind::NamespaceMember => "member",
        SymbolKind::ImportValue | SymbolKind::ImportType => "import",
        SymbolKind::TypeParam => "type parameter",
        SymbolKind::Const | SymbolKind::ConstParam => "const",
        SymbolKind::Field => "field",
        SymbolKind::Param => "param",
        SymbolKind::Local => "let",
        SymbolKind::StaticMut => "static mut",
    }
}

pub fn symbol_documentation(
    snap: &AnalysisSnapshot,
    source: SourceFile,
    symbol: &Symbol,
) -> Option<String> {
    let resolved = arandu_query::passes::resolve(&snap.db, source);
    let docs = resolved
        .docs
        .iter()
        .filter(|(target, _)| target.start <= symbol.span.start && symbol.span.end <= target.end)
        .min_by_key(|(target, _)| target.end.saturating_sub(target.start))?
        .1;
    let text = clean_doc_lines(docs).join("\n");
    (!text.is_empty()).then_some(text)
}

/// Extracts normalized contract lines (`requires ...`, `ensures ...`, `in lo..=hi`)
/// from the defining file's AST and source text.
pub fn symbol_contracts(
    snap: &AnalysisSnapshot,
    source: SourceFile,
    symbol: &Symbol,
) -> Vec<String> {
    let target_source = snap
        .db
        .source_file_by_id(symbol.id.file_id)
        .unwrap_or(source);
    let text = target_source.text(&snap.db);
    let program = match arandu_query::passes::parse(&snap.db, target_source).as_ref() {
        Ok(program) => std::sync::Arc::clone(program),
        Err(_) => {
            let tree = arandu_query::passes::syntax_tree(&snap.db, target_source);
            let file_id = *target_source.file_id(&snap.db);
            let output = arandu_parser::syntax::lower_syntax_to_program_recovering(tree, file_id);
            std::sync::Arc::new(output.program)
        }
    };
    let span_slice = |span: arandu_middle::Span| -> Option<String> {
        let s = usize::try_from(span.start).ok()?;
        let e = usize::try_from(span.end).ok()?;
        Some(
            text.get(s..e)?
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    let mut out = Vec::new();
    program.for_each_decl_recursive(|_decl_id, decl| {
        if !out.is_empty() {
            return;
        }
        match decl {
            arandu_parser::TopLevelDecl::Func(func) => {
                let (span, name) = match &func.name {
                    arandu_parser::FuncName::Free { span, name }
                    | arandu_parser::FuncName::Method { span, name, .. } => (*span, name),
                };
                if span == symbol.span && name.as_str() == symbol.name.as_str() {
                    for clause in &func.contracts {
                        let kw = match clause.kind {
                            arandu_parser::ContractKind::Requires => "requires",
                            arandu_parser::ContractKind::Ensures => "ensures",
                            arandu_parser::ContractKind::Invariant => "invariant",
                            arandu_parser::ContractKind::Decreases => "decreases",
                        };
                        if let Some(expr) = span_slice(program.pool.expr_span(clause.expr)) {
                            out.push(format!("{kw} {expr}"));
                        }
                    }
                }
            }
            arandu_parser::TopLevelDecl::TypeAlias(ta) => {
                if ta.name.as_str() == symbol.name.as_str()
                    && ta.span.start <= symbol.span.start
                    && symbol.span.end <= ta.span.end
                    && let Some(range) = &ta.range
                {
                    let op = if range.inclusive { "..=" } else { ".." };
                    let low = span_slice(program.pool.expr_span(range.low)).unwrap_or_default();
                    let high = span_slice(program.pool.expr_span(range.high)).unwrap_or_default();
                    out.push(format!("in {low}{op}{high}"));
                }
            }
            _ => {}
        }
    });
    out
}

pub fn function_parameter_names(
    snap: &AnalysisSnapshot,
    source: SourceFile,
    symbol: &Symbol,
) -> Vec<String> {
    let program = match arandu_query::passes::parse(&snap.db, source).as_ref() {
        Ok(program) => Some(std::sync::Arc::clone(program)),
        Err(_) => {
            let tree = arandu_query::passes::syntax_tree(&snap.db, source);
            let file_id = *source.file_id(&snap.db);
            let output = arandu_parser::syntax::lower_syntax_to_program_recovering(tree, file_id);
            Some(std::sync::Arc::new(output.program))
        }
    };
    let Some(program) = program else {
        return Vec::new();
    };
    let mut result = Vec::new();
    program.for_each_decl_recursive(|_decl_id, decl| {
        if !result.is_empty() {
            return;
        }
        match decl {
            arandu_parser::TopLevelDecl::Func(func) => {
                let (span, name) = match &func.name {
                    arandu_parser::FuncName::Free { span, name }
                    | arandu_parser::FuncName::Method { span, name, .. } => (*span, name),
                };
                if span == symbol.span && name.as_str() == symbol.name.as_str() {
                    result = func
                        .params
                        .iter()
                        .map(|param| param.name.to_string())
                        .collect();
                }
            }
            arandu_parser::TopLevelDecl::Extern(extern_decl) => {
                if let Some(member) = extern_decl.members.iter().find(|member| {
                    member.name.as_str() == symbol.name.as_str()
                        && member.span.start <= symbol.span.start
                        && symbol.span.end <= member.span.end
                }) {
                    result = member
                        .params
                        .iter()
                        .map(|param| param.name.to_string())
                        .collect();
                }
            }
            _ => {}
        }
    });
    result
}

/// Tightest name/ref/definition containing `offset`.
#[must_use]
pub fn symbol_at(tc: &TypeCheckResult, offset: u32) -> Option<SymbolId> {
    let mut best: Option<(u32, SymbolId)> = None;
    let consider = |map: &FxHashMap<NodeKey, SymbolId>, best: &mut Option<(u32, SymbolId)>| {
        for (key, &sym) in map {
            if key.start <= offset && offset < key.end {
                let w = key.end.saturating_sub(key.start);
                if best.is_none_or(|(bw, _)| w < bw) {
                    *best = Some((w, sym));
                }
            }
        }
    };
    consider(&tc.resolved.value_refs, &mut best);
    consider(&tc.resolved.type_refs, &mut best);
    consider(&tc.resolved.definitions, &mut best);
    best.map(|(_, s)| s)
}

/// Tightest resolved expression containing `offset`.
///
/// Namespace members such as `util.answer` are recorded by the resolver in
/// the dense `expr_symbols` table rather than in `value_refs`; navigation must
/// consume that existing semantic identity instead of reparsing the text.
#[must_use]
pub fn expr_symbol_at(
    program: &arandu_parser::Program,
    tc: &TypeCheckResult,
    offset: u32,
) -> Option<SymbolId> {
    let mut best: Option<(u32, SymbolId)> = None;
    for (index, symbol) in tc.resolved.expr_symbols.iter().enumerate() {
        let Some(symbol) = *symbol else {
            continue;
        };
        let Some(span) = program.pool.expr_spans.get(index) else {
            continue;
        };
        if span.start <= offset && offset < span.end {
            let width = span.end.saturating_sub(span.start);
            if best.is_none_or(|(best_width, _)| width < best_width) {
                best = Some((width, symbol));
            }
        }
    }
    best.map(|(_, symbol)| symbol)
}

/// Word prefix before `offset` for completion filtering.
#[must_use]
pub fn prefix_at(text: &str, offset: u32) -> String {
    let off = (offset as usize).min(text.len());
    let bytes = text.as_bytes();
    let mut i = off;
    while i > 0 {
        let c = bytes[i - 1];
        if c.is_ascii_alphanumeric() || c == b'_' {
            i -= 1;
        } else {
            break;
        }
    }
    text[i..off].to_string()
}
