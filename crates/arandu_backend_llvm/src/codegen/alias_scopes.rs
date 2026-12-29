//! Scoped `noalias` metadata and borrow-window intrinsics (`RFC 0031` / `F2.2`).

use std::collections::BTreeMap;

use arandu_middle::alias_metadata::{AliasScopeId, FuncAliasMetadata};
use arandu_middle::amir::InstrId;

use super::{FuncEmitter, ModuleEmitter, quote_name};

#[derive(Default)]
pub(super) struct FuncAliasScopeMap {
    /// Singleton metadata lists `!N` declared at function entry (`bb0`).
    entry_decl_lists: Vec<usize>,
    /// Metadata list `!N` for each `AliasScopeId` singleton used in `@llvm.experimental.noalias.scope.decl`.
    decl_lists: BTreeMap<InstrId, Vec<usize>>,
    /// Maps each statement `InstrId` to its `!alias.scope !N` metadata ID.
    stmt_alias_lists: BTreeMap<InstrId, usize>,
    /// Maps each statement `InstrId` to its `!noalias !M` metadata ID.
    stmt_noalias_lists: BTreeMap<InstrId, usize>,
}

impl FuncAliasScopeMap {
    pub(super) fn from_metadata(
        module: &ModuleEmitter<'_>,
        func_name: &str,
        meta: &FuncAliasMetadata,
    ) -> Self {
        let mut out = Self::default();
        if meta.entry_scopes.is_empty()
            && meta.windows.is_empty()
            && meta.stmt_alias_scopes.is_empty()
            && meta.stmt_noalias_scopes.is_empty()
        {
            return out;
        }

        let domain_id = module.alloc_alias_domain(func_name);
        let mut scope_nodes: BTreeMap<AliasScopeId, usize> = BTreeMap::new();
        let mut singleton_lists: BTreeMap<AliasScopeId, usize> = BTreeMap::new();

        let mut get_scope = |sid: AliasScopeId| -> (usize, usize) {
            if let (Some(&s), Some(&l)) = (scope_nodes.get(&sid), singleton_lists.get(&sid)) {
                (s, l)
            } else {
                let (s, l) = module.alloc_alias_scope(domain_id, func_name, sid);
                scope_nodes.insert(sid, s);
                singleton_lists.insert(sid, l);
                (s, l)
            }
        };

        for &sid in &meta.entry_scopes {
            let (_, singleton_list) = get_scope(sid);
            out.entry_decl_lists.push(singleton_list);
        }

        for window in &meta.windows {
            let (_, singleton_list) = get_scope(window.scope_id);
            out.decl_lists
                .entry(window.decl_stmt)
                .or_default()
                .push(singleton_list);
        }

        for (&stmt_id, scopes) in &meta.stmt_alias_scopes {
            let nodes: Vec<usize> = scopes.iter().map(|&sid| get_scope(sid).0).collect();
            if !nodes.is_empty() {
                out.stmt_alias_lists
                    .insert(stmt_id, module.alloc_scope_list(&nodes));
            }
        }

        for (&stmt_id, scopes) in &meta.stmt_noalias_scopes {
            let nodes: Vec<usize> = scopes.iter().map(|&sid| get_scope(sid).0).collect();
            if !nodes.is_empty() {
                out.stmt_noalias_lists
                    .insert(stmt_id, module.alloc_scope_list(&nodes));
            }
        }

        out
    }
}

impl<'a> ModuleEmitter<'a> {
    pub(super) fn alloc_metadata_node(&self, make_body: impl FnOnce(usize) -> String) -> usize {
        let mut nodes = self.metadata_nodes.borrow_mut();
        let id = nodes.len();
        let body = make_body(id);
        nodes.push(body);
        id
    }

    pub(super) fn alloc_alias_domain(&self, func_name: &str) -> usize {
        let escaped = quote_name(func_name);
        self.alloc_metadata_node(|id| {
            format!("distinct !{{!{id}, !\"arandu.alias.domain.{escaped}\"}}")
        })
    }

    pub(super) fn alloc_alias_scope(
        &self,
        domain_id: usize,
        func_name: &str,
        scope_id: AliasScopeId,
    ) -> (usize, usize) {
        let escaped = quote_name(func_name);
        let scope_node = self.alloc_metadata_node(|id| {
            format!(
                "distinct !{{!{id}, !{domain_id}, !\"arandu.scope.{escaped}.{}\"}}",
                scope_id.0
            )
        });
        let list_node = self.alloc_metadata_node(|_| format!("!{{!{scope_node}}}"));
        (scope_node, list_node)
    }

    pub(super) fn alloc_scope_list(&self, scope_nodes: &[usize]) -> usize {
        let elems: Vec<String> = scope_nodes.iter().map(|n| format!("!{n}")).collect();
        self.alloc_metadata_node(|_| format!("!{{{}}}", elems.join(", ")))
    }

    pub(super) fn require_noalias_scope_decl(&self) {
        self.require_declaration(
            "llvm.experimental.noalias.scope.decl",
            "declare void @llvm.experimental.noalias.scope.decl(metadata)",
        );
    }
}

impl<'a, 'm> FuncEmitter<'a, 'm> {
    pub(super) fn emit_entry_noalias_decls(&mut self) {
        if self.alias_scopes.entry_decl_lists.is_empty() {
            return;
        }
        self.module.require_noalias_scope_decl();
        for list_id in &self.alias_scopes.entry_decl_lists {
            self.writer.line(format!(
                "call void @llvm.experimental.noalias.scope.decl(metadata !{list_id})"
            ));
        }
    }

    pub(super) fn emit_noalias_decl_if_window(&mut self, stmt_id: InstrId) {
        let Some(lists) = self.alias_scopes.decl_lists.get(&stmt_id).cloned() else {
            return;
        };
        if lists.is_empty() {
            return;
        }
        self.module.require_noalias_scope_decl();
        for list_id in lists {
            self.writer.line(format!(
                "call void @llvm.experimental.noalias.scope.decl(metadata !{list_id})"
            ));
        }
    }

    pub(super) fn mem_alias_suffix(&self) -> String {
        let Some(stmt_id) = self.current_stmt_id else {
            return String::new();
        };
        let mut out = String::new();
        if let Some(&list_id) = self.alias_scopes.stmt_alias_lists.get(&stmt_id) {
            out.push_str(&format!(", !alias.scope !{list_id}"));
        }
        if let Some(&list_id) = self.alias_scopes.stmt_noalias_lists.get(&stmt_id) {
            out.push_str(&format!(", !noalias !{list_id}"));
        }
        out
    }
}
