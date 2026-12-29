//! Contract convergence uses independently lowered bodies in their own type
//! domains. Only structural instance keys and borrow paths cross those domains.

use super::{runtime_raw_unit, Instance, RuntimeUnit};
use crate::{db::FingerprintEq, db::HashEq, ArandCompilerDb, StableHash};
use arandu_middle::amir::{AmirOperand, AmirStmt};
use arandu_middle::types::{ArType, FunctionInstance, ReturnBorrowSummary};
use arandu_middle::{DiagCode, Diagnostic, Span, SymbolId};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug)]
pub struct InstanceContracts {
    pub entries: Vec<(FunctionInstance, ReturnBorrowSummary)>,
    pub diagnostics: Vec<Diagnostic>,
}

impl StableHash for InstanceContracts {
    fn stable_hash(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        hash.update(b"InstanceContracts/v1");
        for (key, summary) in &self.entries {
            hash.update(key.stable_hash().as_bytes());
            crate::stable_hash::hash_return_borrow_summary(&mut hash, summary);
        }
        hash.update(self.diagnostics.stable_hash().as_bytes());
        hash.finalize()
    }
}

fn callee_key(unit: &RuntimeUnit, symbol: SymbolId) -> FunctionInstance {
    unit.instances
        .iter()
        .find(|(id, _)| *id == symbol)
        .map_or_else(
            || FunctionInstance {
                definition: symbol,
                arguments: Vec::new(),
            },
            |(_, key)| key.clone(),
        )
}

fn local_contracts(
    unit: &RuntimeUnit,
    contracts: &FxHashMap<FunctionInstance, ReturnBorrowSummary>,
) -> FxHashMap<SymbolId, ReturnBorrowSummary> {
    let mut local = unit.context.type_info.return_borrow_summaries.clone();
    if let Ok(raw) = &unit.result {
        for id in raw.function.stmts.iter_ids() {
            if let Some(AmirStmt::Call {
                callee: AmirOperand::FunctionRef(symbol),
                ..
            }) = raw.function.stmts.get(id)
            {
                if let Some(summary) = contracts.get(&callee_key(unit, *symbol)) {
                    local.insert(*symbol, summary.clone());
                } else if !unit
                    .context
                    .symbols
                    .try_get(*symbol)
                    .is_some_and(|symbol| symbol.kind == arandu_middle::SymbolKind::ExternFunc)
                {
                    // A signature-compatible formal is not evidence of flow.
                    // Internal SCCs start at the least element, not at the
                    // signature checker's conservative seed.
                    local.remove(symbol);
                }
            }
        }
    }
    local
}

/// Solve the borrow-bearing call closure without a recursive Salsa query or
/// whole-program HIR. Scalar callees cannot contribute a return dependency and
/// are not lowered here. Failed/unbounded graphs never publish guessed origins.
#[salsa::tracked]
#[tracing::instrument(
    level = "trace",
    target = "arandu_query",
    skip(db),
    fields(query = "instance_contracts")
)]
pub fn instance_contracts<'db>(
    db: &'db dyn ArandCompilerDb,
    root: Instance<'db>,
) -> HashEq<InstanceContracts> {
    const MAX_UNITS: usize = 4096;
    let mut pending = std::collections::VecDeque::from([root]);
    let mut seen = FxHashSet::from_iter([root.key(db).clone()]);
    let mut units = Vec::new();
    let mut diagnostics = Vec::new();
    while let Some(instance) = pending.pop_front() {
        db.unwind_if_revision_cancelled();
        let key = instance.key(db).clone();
        let unit = runtime_raw_unit(db, instance);
        let raw = match &unit.result {
            Ok(raw) => raw,
            Err(errors) => {
                diagnostics.extend(errors.iter().cloned());
                break;
            }
        };
        for id in raw.function.stmts.iter_ids() {
            let Some(AmirStmt::Call {
                callee: AmirOperand::FunctionRef(symbol),
                ..
            }) = raw.function.stmts.get(id)
            else {
                continue;
            };
            let Some(signature) = unit.context.type_info.decl_type_id(*symbol) else {
                continue;
            };
            let Some(ArType::Func(_, result)) =
                unit.context.type_info.type_interner.try_resolve(signature)
            else {
                continue;
            };
            if unit
                .context
                .type_info
                .may_borrow_paths(result)
                .is_ok_and(|paths| paths.is_empty())
            {
                continue;
            }
            let called = callee_key(unit, *symbol);
            if unit
                .context
                .symbols
                .try_get(called.definition)
                .is_some_and(|symbol| symbol.kind == arandu_middle::SymbolKind::ExternFunc)
            {
                continue;
            }
            if seen.contains(&called) {
                continue;
            }
            if seen.len() >= MAX_UNITS {
                diagnostics.push(Diagnostic::error(
                    DiagCode::G002GenericInstantiationLimit,
                    "borrow contract instance graph exceeds its unit limit",
                    Span::new(called.definition.file_id, 0, 0),
                ));
                break;
            }
            let Some(file) = db.source_file_by_id(called.definition.file_id) else {
                diagnostics.push(Diagnostic::ice(
                    DiagCode::ICEL001,
                    "borrow contract definition is not registered",
                    Span::new(called.definition.file_id, 0, 0),
                ));
                continue;
            };
            seen.insert(called.clone());
            pending.push_back(Instance::new(db, file, called));
        }
        units.push((key, unit.clone()));
    }
    if !diagnostics.is_empty() {
        return HashEq::new(InstanceContracts {
            entries: Vec::new(),
            diagnostics,
        });
    }
    // Deterministic structural ordering; hashes are not semantic identities.
    // Definitions are ordered first. For one definition, stable structural
    // hashes only order its distinct keys; equality/dedup remains structural.
    units.sort_by_key(|(key, _)| {
        (
            key.definition.file_id,
            key.definition.local_id.0,
            *key.stable_hash().as_bytes(),
        )
    });
    let mut contracts = FxHashMap::default();
    let bound = units
        .iter()
        .filter_map(|(_, unit)| unit.result.as_ref().ok())
        .map(|unit| unit.function.params.len().max(1))
        .sum::<usize>()
        .saturating_mul(arandu_typeck::TypeInfo::MAX_BORROW_PATHS)
        .max(1);
    let mut converged = false;
    for _ in 0..=bound {
        let mut changed = false;
        for (key, unit) in &units {
            db.unwind_if_revision_cancelled();
            let Ok(raw) = &unit.result else {
                continue;
            };
            let local = local_contracts(unit, &contracts);
            let summary = arandu_mir::borrow_interface::infer_function_interface(
                &raw.function,
                &*unit.context.type_info,
                &local,
            )
            .0;
            if contracts.get(key) != Some(&summary) {
                contracts.insert(key.clone(), summary);
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        diagnostics.push(Diagnostic::ice(
            DiagCode::ICEL001,
            "instance borrow contracts did not converge",
            Span::new(root.key(db).definition.file_id, 0, 0),
        ));
    }
    let entries = units
        .into_iter()
        .filter_map(|(key, _)| contracts.remove(&key).map(|summary| (key, summary)))
        .collect();
    HashEq::new(InstanceContracts {
        entries,
        diagnostics,
    })
}

/// Independently validated runtime body. The output retains its unit context
/// and literal pool; a backend may not reinterpret IDs using another unit.
#[salsa::tracked]
#[tracing::instrument(
    level = "trace",
    target = "arandu_query",
    skip(db),
    fields(query = "runtime_unit")
)]
pub fn runtime_unit<'db>(
    db: &'db dyn ArandCompilerDb,
    instance: Instance<'db>,
) -> FingerprintEq<RuntimeUnit> {
    let raw = runtime_raw_unit(db, instance);
    if raw.result.is_err() {
        return raw.clone();
    }
    let contracts = instance_contracts(db, instance);
    let mut result = raw.result.clone();
    let mut borrow_summary = contracts
        .entries
        .iter()
        .find(|(key, _)| key == instance.key(db))
        .map(|(_, summary)| summary.clone());
    let mut analysis_function = None;
    if contracts.diagnostics.is_empty() {
        if let Ok(unit) = &mut result {
            let summaries = contracts
                .entries
                .iter()
                .cloned()
                .collect::<FxHashMap<_, _>>();
            let local = local_contracts(raw, &summaries);
            unit.no_fallback |= *db.memory_policy_config().no_generational_fallback(db);
            let validation = arandu_semantics::finalize_function_unit(unit, &raw.context, &local);
            analysis_function = Some(std::sync::Arc::clone(&unit.function));
            match validation {
                Ok(summary) => borrow_summary = Some(summary),
                Err(errors) => result = Err(errors),
            }
        }
    } else {
        result = Err(contracts.diagnostics.clone());
    }
    RuntimeUnit {
        result,
        context: std::sync::Arc::clone(&raw.context),
        context_identity: raw.context_identity,
        instances: raw.instances.clone(),
        generated_symbols: raw.generated_symbols.clone(),
        borrow_summary,
        analysis_function,
        local: raw.local,
    }
    .into_query_output(db, "runtime_unit")
}

/// Hash-stable per-instance optimization summary combining alias/memory
/// attributes (`RFC 0031`) and AMIR runtime requirements (`RFC 0027`).
///
/// Computed from [`runtime_unit`] so editing a function body without changing
/// its memory or runtime effects hits Salsa early cutoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceOptSummary {
    pub memory_attrs: arandu_middle::alias_metadata::FuncMemoryAttrs,
    pub runtime_requirements: arandu_middle::runtime_requirements::RuntimeRequirements,
}

impl StableHash for InstanceOptSummary {
    fn stable_hash(&self) -> blake3::Hash {
        let mut h = blake3::Hasher::new();
        h.update(b"InstanceOptSummary/v2");
        let m = &self.memory_attrs;
        h.update(&[
            u8::from(m.read_none),
            u8::from(m.read_only),
            u8::from(m.arg_mem_read_only),
            u8::from(m.arg_mem_read_write),
        ]);
        h.update(&(m.no_alias_params.len() as u64).to_le_bytes());
        for p in &m.no_alias_params {
            h.update(&(p.as_usize() as u64).to_le_bytes());
        }
        h.update(&(m.read_only_params.len() as u64).to_le_bytes());
        for p in &m.read_only_params {
            h.update(&(p.as_usize() as u64).to_le_bytes());
        }
        h.update(&(m.copy_ro_params.len() as u64).to_le_bytes());
        for p in &m.copy_ro_params {
            h.update(&(p.as_usize() as u64).to_le_bytes());
        }
        match m.return_range {
            Some((min, max)) => {
                h.update(&[1]);
                h.update(&min.to_le_bytes());
                h.update(&max.to_le_bytes());
            }
            None => {
                h.update(&[0]);
            }
        }
        h.update(&[u8::from(m.returns_non_null)]);
        let r = &self.runtime_requirements;
        h.update(&[
            u8::from(r.task_arena),
            u8::from(r.gen_arena),
            u8::from(r.heap),
            u8::from(r.coroutine),
            u8::from(r.threads),
            u8::from(r.host_io),
            u8::from(r.cpu_features),
            u8::from(r.string_ops),
            u8::from(r.math_float),
        ]);
        h.finalize()
    }
}

/// Tracked, hash-stable optimization summary for a validated runtime instance.
#[salsa::tracked]
#[tracing::instrument(
    level = "trace",
    target = "arandu_query",
    skip(db),
    fields(query = "instance_opt_summary")
)]
pub fn instance_opt_summary<'db>(
    db: &'db dyn ArandCompilerDb,
    instance: Instance<'db>,
) -> Option<HashEq<InstanceOptSummary>> {
    let unit = runtime_unit(db, instance);
    let func_unit = unit.result.as_ref().ok()?;
    let symbols = &*unit.context.symbols;
    let type_info = &*unit.context.type_info;
    let interner = &type_info.type_interner;
    let memory_attrs = arandu_mir::alias_metadata::compute_single_func_memory_attrs(
        &func_unit.function,
        symbols,
        interner,
        Some(type_info),
        &func_unit.literals,
    );
    let runtime_requirements =
        arandu_middle::runtime_requirements::analyze_func_runtime_requirements(
            &func_unit.function,
            symbols,
            interner,
        );
    Some(HashEq::new(InstanceOptSummary {
        memory_attrs,
        runtime_requirements,
    }))
}

/// Collects Salsa-cached [`instance_opt_summary`] entries across `instances`,
/// returning seeded per-symbol memory attributes and the union of all runtime
/// requirements.
#[must_use]
pub fn collect_program_opt_summaries(
    db: &dyn ArandCompilerDb,
    instances: &[(SymbolId, FunctionInstance)],
) -> (
    std::collections::BTreeMap<SymbolId, arandu_middle::alias_metadata::FuncMemoryAttrs>,
    arandu_middle::runtime_requirements::RuntimeRequirements,
) {
    let mut attrs = std::collections::BTreeMap::new();
    let mut requirements = arandu_middle::runtime_requirements::RuntimeRequirements::default();
    for (sym, key) in instances {
        let Some(file) = db.source_file_by_id(key.definition.file_id) else {
            continue;
        };
        let instance = Instance::new(db, file, key.clone());
        if let Some(summary) = instance_opt_summary(db, instance).as_ref() {
            attrs.insert(*sym, summary.memory_attrs.clone());
            requirements = requirements.union(summary.runtime_requirements);
        }
    }
    (attrs, requirements)
}
