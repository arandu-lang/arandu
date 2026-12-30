use super::DeclarationHir;
use crate::ctfe::item_staged_typing as item_typing;
use crate::db::HashEq;
use crate::passes::{declaration_signatures, item_source_input, parse, PreparedHir};
use crate::{ArandCompilerDb, SourceFile, StableHash};

pub(super) fn declaration_hir_from(
    db: &dyn ArandCompilerDb,
    file: SourceFile,
    headers_only: bool,
) -> HashEq<DeclarationHir> {
    let declared = if headers_only {
        crate::passes::header_signatures(db, file)
    } else {
        declaration_signatures(db, file)
    };
    let parsed = parse(db, file);
    let mut checked = (**declared).clone();
    let mut fingerprint = blake3::Hasher::new();
    fingerprint.update(b"DeclarationHir/v1");
    // Declaration positions shift with every length change of an earlier body,
    // so they stay out of the surface that importers observe.
    let mut positions = blake3::Hasher::new();
    let mut hir = None;
    let mut diagnostics = Vec::new();
    if let Ok(program) = &**parsed {
        let mut bodies = Vec::new();
        program.for_each_decl_recursive(|_, declaration| {
            if let arandu_parser::TopLevelDecl::Func(function) = declaration {
                bodies.push(function.body.span);
            }
        });
        // Resolution visits all bodies. Their errors belong to their own
        // function units, not to the declaration-only HIR context.
        checked.diagnostics.retain(|diagnostic| {
            !bodies.iter().any(|span| {
                diagnostic.span.file_id == span.file_id
                    && diagnostic.span.start >= span.start
                    && diagnostic.span.end <= span.end
            })
        });
        program.for_each_decl_recursive(|_, declaration| {
            if !matches!(declaration, arandu_parser::TopLevelDecl::Const(_)) {
                return;
            }
            if let Some(symbol) = arandu_typeck::primary_def_key(declaration)
                .and_then(|key| checked.resolved.definitions.get(&key))
                .copied()
            {
                if headers_only {
                    let mut item = arandu_typeck::check_item_body_only(
                        declared,
                        program,
                        symbol,
                        crate::passes::database_target_info(db),
                    );
                    crate::ctfe::globals::stage_initializer(
                        &mut item,
                        program,
                        symbol,
                        *db.target_config().data_layout(db),
                    );
                    checked.type_info_mut().merge_from(&item.type_info);
                    checked.diagnostics.extend(item.diagnostics);
                } else {
                    let item = item_typing(db, file, symbol);
                    checked.type_info_mut().merge_from(&item.type_info);
                    checked.diagnostics.extend(item.diagnostics.iter().cloned());
                }
                fingerprint.update(item_source_input(db, file, symbol).stable_hash().as_bytes());
            }
        });
        let text = file.text(db);
        for import in &program.imports {
            let span = import.span();
            if let Some(source) = text.get(span.start as usize..span.end as usize) {
                fingerprint.update(source.as_bytes());
            }
        }
        match arandu_semantics::lower_declarations_to_hir(&mut checked, program) {
            Ok(declarations) => {
                for &id in &declarations.decls {
                    let declaration = declarations.pool.decl(id);
                    let span = declaration.span();
                    fingerprint.update(&span.file_id.to_le_bytes());
                    positions.update(&span.start.to_le_bytes());
                    positions.update(&span.end.to_le_bytes());
                    if let arandu_middle::hir::HirDecl::Func(function) = declaration {
                        fingerprint
                            .update(&[u8::from(function.is_async), u8::from(function.no_fallback)]);
                        for parameter in declarations.pool.params_list(function.params) {
                            let receiver = match parameter.receiver_kind {
                                None => 0,
                                Some(arandu_middle::hir::ReceiverKind::Shared) => 1,
                                Some(arandu_middle::hir::ReceiverKind::Mut) => 2,
                                Some(arandu_middle::hir::ReceiverKind::Own) => 3,
                            };
                            fingerprint.update(&[u8::from(parameter.is_receiver), receiver]);
                        }
                    }
                }
                hir = Some(declarations);
            }
            Err(errors) => diagnostics = errors,
        }
    }
    // Resolution allocates the symbols of bodies after every declaration, so
    // the dense symbols the headers end with bound what importers observe.
    let body_from = crate::passes::resolved_headers(db, file)
        .declarations
        .symbols
        .iter_own()
        .filter(|symbol| !symbol.id.is_synthetic())
        .count();
    // Importers merge only the importable view of the tables (INC.3a): a
    // fact this file merged from its own imports and never names in its
    // surface stays out of what they observe.
    let importable = crate::passes::importable_type_info(db, file, &checked).map(|info| {
        let mut view = checked.clone();
        view.type_info = std::sync::Arc::new(info);
        view
    });
    let body_from = u32::try_from(body_from).unwrap_or(u32::MAX);
    let contracts_hash = crate::runtime::module_contract_surfaces_hash(db, file);
    fingerprint.update(contracts_hash.as_bytes());
    let mut full = fingerprint.clone();
    fingerprint.update(
        crate::stable_hash::declaration_surface_hash(
            importable.as_ref().unwrap_or(&checked),
            body_from,
        )
        .as_bytes(),
    );
    fingerprint.update(diagnostics.stable_hash().as_bytes());
    fingerprint.update(&[u8::from(hir.is_some())]);
    let surface = fingerprint.finalize();
    // The file's own consumers read the whole tables, imported facts
    // included: its identity covers them (`runtime_program` composes on them).
    full.update(crate::stable_hash::declaration_surface_hash(&checked, body_from).as_bytes());
    let mut with_positions = blake3::Hasher::new();
    with_positions.update(surface.as_bytes());
    with_positions.update(full.finalize().as_bytes());
    with_positions.update(positions.finalize().as_bytes());
    let fingerprint = with_positions.finalize();
    HashEq::new(DeclarationHir {
        artifacts: PreparedHir {
            hir,
            type_check: checked,
            diagnostics,
            source_fingerprint: fingerprint,
        },
        fingerprint,
        surface,
    })
}
