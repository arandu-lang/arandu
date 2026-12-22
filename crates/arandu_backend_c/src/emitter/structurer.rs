//! Idiomatic C control-flow structuring via Beyond Relooper (`RFC 0018`, Norman Ramsey ICFP '22)
//! and collision-free source local naming.

use std::fmt::Write;

use arandu_middle::amir::reachability::terminator_targets;
use arandu_middle::amir::{
    AmirFunc, AmirOperand, AmirStmt, AmirTerminator, BlockId, Dominators, InstrId, TrapKind,
    reverse_post_order,
};
use arandu_mir::loop_info::{LoopForest, LoopId};
use rustc_hash::{FxHashMap, FxHashSet};

use super::CEmitter;
use crate::CStyle;

const C11_KEYWORDS_AND_RESERVED: &[&str] = &[
    "auto",
    "break",
    "case",
    "char",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extern",
    "float",
    "for",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "register",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "typedef",
    "union",
    "unsigned",
    "void",
    "volatile",
    "while",
    "_Alignas",
    "_Alignof",
    "_Atomic",
    "_Bool",
    "_Complex",
    "_Generic",
    "_Imaginary",
    "_Noreturn",
    "_Static_assert",
    "_Thread_local",
    "NULL",
    "true",
    "false",
    "bool",
    "size_t",
    "ssize_t",
    "ptrdiff_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "uintptr_t",
    "intptr_t",
    "main",
    "printf",
    "fprintf",
    "snprintf",
    "malloc",
    "calloc",
    "realloc",
    "free",
    "abort",
    "exit",
    "memcpy",
    "memmove",
    "memset",
    "memcmp",
    "strlen",
    "errno",
];

fn sanitize_c_local_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, ch) in raw.chars().enumerate() {
        let valid = ch.is_ascii_alphanumeric() || ch == '_';
        if idx == 0 && ch.is_ascii_digit() {
            out.push('_');
        }
        if valid {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    if out.is_empty() {
        return String::new();
    }
    if out.starts_with("ar_") || out.starts_with("bb") {
        out.push_str("_v");
    }
    out
}

/// Builds deterministic, collision-free C variable names for `func.locals`.
///
/// In [`CStyle::Flat`], returns empty so callers emit canonical `l{i}`.
/// In [`CStyle::Pretty`], uses sanitized symbol names when available and free
/// from C11/temp/param/local collisions.
pub(super) fn build_local_names(
    func: &AmirFunc,
    symbols: &arandu_middle::SymbolTable,
    style: CStyle,
) -> Vec<String> {
    if style == CStyle::Flat {
        return Vec::new();
    }
    let mut used: FxHashSet<String> = C11_KEYWORDS_AND_RESERVED
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    for i in 0..func.temps.len() {
        used.insert(format!("t{i}"));
        used.insert(format!("p{i}"));
    }

    let mut names = Vec::with_capacity(func.locals.len());
    for (idx, local) in func.locals.iter().enumerate() {
        let raw_candidate = local
            .symbol
            .and_then(|sym| symbols.try_get(sym))
            .map(|def| def.name.as_str())
            .map(sanitize_c_local_ident)
            .filter(|s| !s.is_empty());

        let base = raw_candidate.unwrap_or_else(|| format!("l{idx}"));
        let chosen = if !used.contains(&base) {
            base
        } else {
            let mut suffix = 1usize;
            loop {
                let candidate = format!("{base}_{suffix}");
                if !used.contains(&candidate) {
                    break candidate;
                }
                suffix += 1;
            }
        };
        used.insert(chosen.clone());
        names.push(chosen);
    }
    names
}

enum CItem {
    Label(BlockId),
    BlockStmts(BlockId),
    EdgeArgs {
        target: BlockId,
        args: Vec<AmirOperand>,
    },
    Goto(BlockId),
    Continue,
    Break,
    Return,
    Unreachable,
    Trap(TrapKind),
    If {
        condition: AmirOperand,
        negate: bool,
        then_body: Vec<CItem>,
        else_body: Vec<CItem>,
    },
    Switch {
        discriminant: AmirOperand,
        cases: Vec<(i128, Vec<CItem>)>,
        default: Vec<CItem>,
    },
    WhileTrue {
        body: Vec<CItem>,
    },
}

#[derive(Clone)]
struct Ctx {
    loop_header: Option<BlockId>,
    loop_break: Option<BlockId>,
    loop_break_aliases: Vec<BlockId>,
    in_switch: bool,
    stop_before: Vec<BlockId>,
}

struct Structurer<'a> {
    func: &'a AmirFunc,
    doms: Dominators,
    loops: LoopForest,
    rpo: Vec<BlockId>,
    rpo_pos: Vec<usize>,
    reachable: Vec<bool>,
    in_degree: Vec<usize>,
    loop_by_header: FxHashMap<BlockId, LoopId>,
    emitted: Vec<bool>,
    label_needed: Vec<bool>,
}

impl<'a> Structurer<'a> {
    fn new(func: &'a AmirFunc) -> Self {
        let n = func.blocks.len();
        let doms = Dominators::new(func);
        let loops = LoopForest::compute(func, &doms);
        let rpo = reverse_post_order(func);
        let mut rpo_pos = vec![usize::MAX; n];
        let mut reachable = vec![false; n];
        for (pos, &bid) in rpo.iter().enumerate() {
            if bid.as_usize() < n {
                rpo_pos[bid.as_usize()] = pos;
                reachable[bid.as_usize()] = true;
            }
        }
        let mut in_degree = vec![0usize; n];
        for &bid in &rpo {
            for target in terminator_targets(&func.block(bid).terminator) {
                if target.as_usize() < n {
                    in_degree[target.as_usize()] += 1;
                }
            }
        }
        let mut loop_by_header = FxHashMap::default();
        for lp in &loops.loops {
            loop_by_header.entry(lp.header).or_insert(lp.id);
        }

        Self {
            func,
            doms,
            loops,
            rpo,
            rpo_pos,
            reachable,
            in_degree,
            loop_by_header,
            emitted: vec![false; n],
            label_needed: vec![false; n],
        }
    }

    fn is_reachable(&self, bid: BlockId) -> bool {
        bid.as_usize() < self.reachable.len() && self.reachable[bid.as_usize()]
    }

    fn is_single_forward_entry(&self, from: BlockId, target: BlockId) -> bool {
        if !self.is_reachable(target) || self.emitted[target.as_usize()] {
            return false;
        }
        if let Some(&loop_id) = self.loop_by_header.get(&target) {
            let lp = &self.loops.loops[loop_id.as_usize()];
            return lp.single_entry_pred == Some(from);
        }
        self.in_degree[target.as_usize()] == 1
    }

    fn same_loop(&self, a: BlockId, b: BlockId) -> bool {
        self.loops.block_loop.get(a.as_usize()).copied().flatten()
            == self.loops.block_loop.get(b.as_usize()).copied().flatten()
    }

    fn find_if_merge(&self, branch_block: BlockId, ctx: &Ctx) -> Option<BlockId> {
        let mut best: Option<(usize, BlockId)> = None;
        for &cand in &self.rpo {
            if cand == branch_block
                || Some(cand) == ctx.loop_header
                || Some(cand) == ctx.loop_break
                || ctx.stop_before.contains(&cand)
                || self.emitted[cand.as_usize()]
                || self.in_degree[cand.as_usize()] < 2
                || self.loop_by_header.contains_key(&cand)
            {
                continue;
            }
            if !self.doms.dominates(branch_block, cand) || !self.same_loop(branch_block, cand) {
                continue;
            }
            let pos = self.rpo_pos[cand.as_usize()];
            if best.is_none_or(|(bpos, _)| pos < bpos) {
                best = Some((pos, cand));
            }
        }
        best.map(|(_, b)| b)
    }

    fn is_empty_goto(&self, bid: BlockId) -> Option<BlockId> {
        let block = self.func.block(bid);
        let empty = block
            .statements
            .iter_ids::<InstrId>()
            .all(|id| matches!(self.func.stmt(id), AmirStmt::Nop | AmirStmt::StorageDead(_)));
        if empty
            && let AmirTerminator::Goto { target, args } = &block.terminator
            && args.is_empty()
            && self
                .func
                .block_params(self.func.block(*target).params)
                .is_empty()
        {
            Some(*target)
        } else {
            None
        }
    }

    fn resolve_loop_break(
        &self,
        lp: &arandu_mir::loop_info::NaturalLoop,
        ctx: &Ctx,
    ) -> (Option<BlockId>, Vec<BlockId>) {
        if ctx.in_switch || lp.exit_blocks.is_empty() {
            return (None, Vec::new());
        }
        if lp.exit_blocks.len() == 1 {
            let ex = lp.exit_blocks[0];
            if self.is_reachable(ex)
                && !self.emitted[ex.as_usize()]
                && !ctx.stop_before.contains(&ex)
                && self
                    .func
                    .predecessors(ex)
                    .iter()
                    .all(|p| !self.is_reachable(*p) || lp.contains(*p))
            {
                return (Some(ex), Vec::new());
            }
            return (None, Vec::new());
        }

        // Handle O0 break/exit trampolines: an empty exit block `bb7 -> goto bb3`
        // shares the exact continuation `bb3` of the loop's natural exit.
        let mut canonical = None;
        let mut aliases = Vec::new();
        for &ex in &lp.exit_blocks {
            if !self.is_reachable(ex) || self.emitted[ex.as_usize()] {
                return (None, Vec::new());
            }
            if let Some(target) = self.is_empty_goto(ex)
                && self
                    .func
                    .predecessors(ex)
                    .iter()
                    .all(|p| !self.is_reachable(*p) || lp.contains(*p))
                && !self.emitted[target.as_usize()]
            {
                aliases.push(ex);
                if canonical.is_some_and(|c| c != target) {
                    return (None, Vec::new());
                }
                canonical = Some(target);
            } else {
                if canonical.is_some_and(|c| c != ex) {
                    return (None, Vec::new());
                }
                canonical = Some(ex);
            }
        }

        let Some(bt) = canonical else {
            return (None, Vec::new());
        };
        if self.emitted[bt.as_usize()]
            || ctx.stop_before.contains(&bt)
            || !self
                .func
                .predecessors(bt)
                .iter()
                .all(|p| !self.is_reachable(*p) || lp.contains(*p) || aliases.contains(p))
        {
            return (None, Vec::new());
        }
        (Some(bt), aliases)
    }

    fn structure(mut self) -> (Vec<CItem>, Vec<bool>) {
        let mut root = Vec::new();
        if self.func.blocks.is_empty() {
            return (root, self.label_needed);
        }
        let top_ctx = Ctx {
            loop_header: None,
            loop_break: None,
            loop_break_aliases: Vec::new(),
            in_switch: false,
            stop_before: Vec::new(),
        };
        let rpo = self.rpo.clone();
        if let Some(&entry) = rpo.first() {
            self.emit_block_or_loop(entry, &top_ctx, &mut root);
        }
        for bid in rpo {
            if !self.emitted[bid.as_usize()] {
                self.emit_block_or_loop(bid, &top_ctx, &mut root);
            }
        }
        (root, self.label_needed)
    }

    fn emit_block_or_loop(&mut self, bid: BlockId, ctx: &Ctx, out: &mut Vec<CItem>) {
        if !self.is_reachable(bid) || self.emitted[bid.as_usize()] {
            return;
        }
        if let Some(&loop_id) = self.loop_by_header.get(&bid)
            && ctx.loop_header != Some(bid)
        {
            let lp = self.loops.loops[loop_id.as_usize()].clone();
            let (break_target, break_aliases) = self.resolve_loop_break(&lp, ctx);
            for &alias in &break_aliases {
                self.emitted[alias.as_usize()] = true;
            }

            let loop_ctx = Ctx {
                loop_header: Some(bid),
                loop_break: break_target,
                loop_break_aliases: break_aliases,
                in_switch: false,
                stop_before: Vec::new(),
            };
            let mut loop_body = Vec::new();
            self.emit_plain_block(bid, &loop_ctx, &mut loop_body);
            let rpo = self.rpo.clone();
            for body_block in rpo {
                if lp.contains(body_block) && !self.emitted[body_block.as_usize()] {
                    self.emit_block_or_loop(body_block, &loop_ctx, &mut loop_body);
                }
            }
            out.push(CItem::WhileTrue { body: loop_body });

            if let Some(bt) = break_target
                && !self.emitted[bt.as_usize()]
                && !ctx.stop_before.contains(&bt)
            {
                self.emit_block_or_loop(bt, ctx, out);
            }
            return;
        }

        self.emit_plain_block(bid, ctx, out);
    }

    fn emit_plain_block(&mut self, bid: BlockId, ctx: &Ctx, out: &mut Vec<CItem>) {
        if self.emitted[bid.as_usize()] {
            return;
        }
        self.emitted[bid.as_usize()] = true;
        out.push(CItem::Label(bid));
        out.push(CItem::BlockStmts(bid));

        match &self.func.block(bid).terminator {
            AmirTerminator::Return => out.push(CItem::Return),
            AmirTerminator::Unreachable => out.push(CItem::Unreachable),
            AmirTerminator::Trap(kind) => out.push(CItem::Trap(*kind)),
            AmirTerminator::Goto { target, args }
            | AmirTerminator::Suspend {
                resume: target,
                args,
                ..
            } => {
                if !args.is_empty() {
                    out.push(CItem::EdgeArgs {
                        target: *target,
                        args: args.clone(),
                    });
                }
                self.emit_edge_target(bid, *target, ctx, out);
            }
            AmirTerminator::Branch {
                condition,
                if_true,
                true_args,
                if_false,
                false_args,
            } => {
                let merge = self.find_if_merge(bid, ctx);
                let mut arm_stop = ctx.stop_before.clone();
                if let Some(m) = merge
                    && !arm_stop.contains(&m)
                {
                    arm_stop.push(m);
                }
                let arm_ctx = Ctx {
                    loop_header: ctx.loop_header,
                    loop_break: ctx.loop_break,
                    loop_break_aliases: ctx.loop_break_aliases.clone(),
                    in_switch: ctx.in_switch,
                    stop_before: arm_stop,
                };

                let mut then_body = Vec::new();
                if !true_args.is_empty() {
                    then_body.push(CItem::EdgeArgs {
                        target: *if_true,
                        args: true_args.clone(),
                    });
                }
                self.emit_edge_target(bid, *if_true, &arm_ctx, &mut then_body);

                let mut else_body = Vec::new();
                if !false_args.is_empty() {
                    else_body.push(CItem::EdgeArgs {
                        target: *if_false,
                        args: false_args.clone(),
                    });
                }
                self.emit_edge_target(bid, *if_false, &arm_ctx, &mut else_body);

                if then_body.is_empty() && !else_body.is_empty() {
                    out.push(CItem::If {
                        condition: *condition,
                        negate: true,
                        then_body: else_body,
                        else_body: Vec::new(),
                    });
                } else {
                    out.push(CItem::If {
                        condition: *condition,
                        negate: false,
                        then_body,
                        else_body,
                    });
                }

                if let Some(m) = merge
                    && !self.emitted[m.as_usize()]
                    && !ctx.stop_before.contains(&m)
                {
                    self.emit_block_or_loop(m, ctx, out);
                }
            }
            AmirTerminator::SwitchInt {
                discriminant,
                targets,
                otherwise,
            } => {
                let merge = self.find_if_merge(bid, ctx);
                let mut sw_stop = ctx.stop_before.clone();
                if let Some(m) = merge
                    && !sw_stop.contains(&m)
                {
                    sw_stop.push(m);
                }
                let sw_ctx = Ctx {
                    loop_header: ctx.loop_header,
                    loop_break: ctx.loop_break,
                    loop_break_aliases: ctx.loop_break_aliases.clone(),
                    in_switch: true,
                    stop_before: sw_stop,
                };

                let mut cases = Vec::with_capacity(targets.len());
                for (val, target, args) in targets {
                    let mut case_body = Vec::new();
                    if !args.is_empty() {
                        case_body.push(CItem::EdgeArgs {
                            target: *target,
                            args: args.clone(),
                        });
                    }
                    self.emit_edge_target(bid, *target, &sw_ctx, &mut case_body);
                    cases.push((*val, case_body));
                }

                let mut default = Vec::new();
                if !otherwise.1.is_empty() {
                    default.push(CItem::EdgeArgs {
                        target: otherwise.0,
                        args: otherwise.1.clone(),
                    });
                }
                self.emit_edge_target(bid, otherwise.0, &sw_ctx, &mut default);

                out.push(CItem::Switch {
                    discriminant: *discriminant,
                    cases,
                    default,
                });

                if let Some(m) = merge
                    && !self.emitted[m.as_usize()]
                    && !ctx.stop_before.contains(&m)
                {
                    self.emit_block_or_loop(m, ctx, out);
                }
            }
        }
    }

    fn emit_edge_target(
        &mut self,
        from: BlockId,
        target: BlockId,
        ctx: &Ctx,
        out: &mut Vec<CItem>,
    ) {
        if Some(target) == ctx.loop_header {
            out.push(CItem::Continue);
            return;
        }
        if !ctx.in_switch
            && (Some(target) == ctx.loop_break || ctx.loop_break_aliases.contains(&target))
        {
            out.push(CItem::Break);
            return;
        }
        if ctx.stop_before.contains(&target) {
            return;
        }
        let can_inline_loop = self
            .loop_by_header
            .get(&target)
            .is_some_and(|_| self.is_single_forward_entry(from, target));
        let same_region = self.same_loop(from, target) || can_inline_loop;
        if self.is_single_forward_entry(from, target) && same_region {
            self.emit_block_or_loop(target, ctx, out);
            return;
        }
        self.label_needed[target.as_usize()] = true;
        out.push(CItem::Goto(target));
    }
}

fn item_list_terminates(items: &[CItem]) -> bool {
    let Some(last) = items.last() else {
        return false;
    };
    match last {
        CItem::Goto(_)
        | CItem::Continue
        | CItem::Break
        | CItem::Return
        | CItem::Unreachable
        | CItem::Trap(_) => true,
        CItem::If {
            then_body,
            else_body,
            ..
        } => {
            !then_body.is_empty()
                && !else_body.is_empty()
                && item_list_terminates(then_body)
                && item_list_terminates(else_body)
        }
        _ => false,
    }
}

impl<'a> CEmitter<'a> {
    pub(super) fn emit_pretty_func_body(&mut self, func: &AmirFunc) {
        let (items, label_needed) = Structurer::new(func).structure();
        self.render_c_items(&items, &label_needed, func, 1);
    }

    fn render_c_items(
        &mut self,
        items: &[CItem],
        label_needed: &[bool],
        func: &AmirFunc,
        depth: usize,
    ) {
        let indent = "    ".repeat(depth);
        for item in items {
            match item {
                CItem::Label(bid) => {
                    if label_needed.get(bid.as_usize()).copied().unwrap_or(false) {
                        let _ = writeln!(&mut self.output, "bb{}:", bid.as_usize());
                    }
                }
                CItem::BlockStmts(bid) => {
                    self.emit_indented_block_stmts(*bid, func, depth);
                }
                CItem::EdgeArgs { target, args } => {
                    self.emit_block_arguments(*target, args, func, &indent);
                }
                CItem::Goto(target) => {
                    let _ = writeln!(&mut self.output, "{indent}goto bb{};", target.as_usize());
                }
                CItem::Continue => {
                    let _ = writeln!(&mut self.output, "{indent}continue;");
                }
                CItem::Break => {
                    let _ = writeln!(&mut self.output, "{indent}break;");
                }
                CItem::Return => {
                    self.emit_indented_terminator(&AmirTerminator::Return, func, depth);
                }
                CItem::Unreachable => {
                    let _ = writeln!(&mut self.output, "{indent}AR_UNREACHABLE();");
                }
                CItem::Trap(kind) => {
                    let _ = writeln!(&mut self.output, "{indent}{};", super::trap_call(*kind));
                }
                CItem::If {
                    condition,
                    negate,
                    then_body,
                    else_body,
                } => {
                    let cond_str = self.format_operand(condition, func);
                    if *negate {
                        let _ = writeln!(&mut self.output, "{indent}if (!({cond_str})) {{");
                    } else {
                        let _ = writeln!(&mut self.output, "{indent}if ({cond_str}) {{");
                    }
                    self.render_c_items(then_body, label_needed, func, depth + 1);
                    if !else_body.is_empty() {
                        let _ = writeln!(&mut self.output, "{indent}}} else {{");
                        self.render_c_items(else_body, label_needed, func, depth + 1);
                    }
                    let _ = writeln!(&mut self.output, "{indent}}}");
                }
                CItem::Switch {
                    discriminant,
                    cases,
                    default,
                } => {
                    let discr_str = self.format_operand(discriminant, func);
                    let _ = writeln!(&mut self.output, "{indent}switch ({discr_str}) {{");
                    let case_indent = "    ".repeat(depth + 1);
                    for (val, body) in cases {
                        let _ = writeln!(&mut self.output, "{case_indent}case {val}:");
                        self.render_c_items(body, label_needed, func, depth + 2);
                        if !item_list_terminates(body) {
                            let _ = writeln!(&mut self.output, "{case_indent}    break;");
                        }
                    }
                    let _ = writeln!(&mut self.output, "{case_indent}default:");
                    self.render_c_items(default, label_needed, func, depth + 2);
                    if !item_list_terminates(default) {
                        let _ = writeln!(&mut self.output, "{case_indent}    break;");
                    }
                    let _ = writeln!(&mut self.output, "{indent}}}");
                }
                CItem::WhileTrue { body } => {
                    let _ = writeln!(&mut self.output, "{indent}while (1) {{");
                    self.render_c_items(body, label_needed, func, depth + 1);
                    let _ = writeln!(&mut self.output, "{indent}}}");
                }
            }
        }
    }

    fn emit_indented_block_stmts(&mut self, bid: BlockId, func: &AmirFunc, depth: usize) {
        let extra = if depth > 1 {
            "    ".repeat(depth - 1)
        } else {
            String::new()
        };
        let surrounding = std::mem::take(&mut self.output);
        let stmt_ids: Vec<_> = func
            .block(bid)
            .statements
            .iter_ids::<arandu_middle::amir::InstrId>()
            .collect();
        for id in stmt_ids {
            self.current_initializer = Some(id);
            self.emit_stmt(func.stmt(id), func);
        }
        self.current_initializer = None;
        let captured = std::mem::replace(&mut self.output, surrounding);
        if extra.is_empty() {
            self.output.push_str(&captured);
        } else {
            for line in captured.split_inclusive('\n') {
                if !line.trim().is_empty() {
                    self.output.push_str(&extra);
                }
                self.output.push_str(line);
            }
        }
    }

    fn emit_indented_terminator(&mut self, term: &AmirTerminator, func: &AmirFunc, depth: usize) {
        let extra = if depth > 1 {
            "    ".repeat(depth - 1)
        } else {
            String::new()
        };
        let surrounding = std::mem::take(&mut self.output);
        self.emit_terminator(term, func);
        let captured = std::mem::replace(&mut self.output, surrounding);
        if extra.is_empty() {
            self.output.push_str(&captured);
        } else {
            for line in captured.split_inclusive('\n') {
                if !line.trim().is_empty() {
                    self.output.push_str(&extra);
                }
                self.output.push_str(line);
            }
        }
    }
}
