//! Format-independent method bodies. IDs are dense and one-based. Expressions
//! are evaluated left to right. Only `Assign` and `Catch` define locals.
use super::{Expr, LocalVarExpr, StmtArena, StmtId, Terminator};
use crate::cfg::{BasicBlock, BlockId, Cfg, DomTree, ExceptionRange, ENTRY_BLOCK, EXIT_BLOCK};
use crate::types::java_type::JavaType;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value {
    pub expr: Expr,
    pub ty: JavaType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IrInstruction {
    Assign {
        target: LocalVarExpr,
        value: Expr,
    },
    Effect(Expr),
    Catch(LocalVarExpr),
    /// An allocation on a path that terminates before initialization.
    UninitializedAllocation(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    Goto(BlockId),
    Branch {
        condition: Expr,
        taken: BlockId,
        fallthrough: BlockId,
    },
    Switch {
        selector: Expr,
        cases: Vec<(i32, BlockId)>,
        default: BlockId,
    },
    Return(Option<Value>),
    Throw(Expr),
}

impl Exit {
    pub fn terminator(&self) -> Terminator {
        match self {
            Self::Goto(id) => Terminator::Goto(*id),
            Self::Branch {
                taken, fallthrough, ..
            } => Terminator::Branch {
                taken: *taken,
                fallthrough: *fallthrough,
            },
            Self::Switch { cases, default, .. } => Terminator::Switch {
                cases: cases.clone(),
                default: *default,
            },
            Self::Return(_) => Terminator::Return,
            Self::Throw(_) => Terminator::Throw,
        }
    }
    pub fn successors(&self) -> Vec<BlockId> {
        match self {
            Self::Goto(id) => vec![*id],
            Self::Branch {
                taken, fallthrough, ..
            } => vec![*taken, *fallthrough],
            Self::Switch { cases, default, .. } => {
                let mut seen = std::collections::HashSet::new();
                std::iter::once(*default)
                    .chain(cases.iter().map(|x| x.1))
                    .filter(|id| seen.insert(*id))
                    .collect()
            }
            Self::Return(_) | Self::Throw(_) => vec![],
        }
    }
    pub fn expression(&self) -> Option<&Expr> {
        match self {
            Self::Return(Some(value)) => Some(&value.expr),
            Self::Throw(e)
            | Self::Switch { selector: e, .. }
            | Self::Branch { condition: e, .. } => Some(e),
            _ => None,
        }
    }
    pub fn expression_mut(&mut self) -> Option<&mut Expr> {
        match self {
            Self::Return(Some(value)) => Some(&mut value.expr),
            Self::Throw(e)
            | Self::Switch { selector: e, .. }
            | Self::Branch { condition: e, .. } => Some(e),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrBlock {
    pub instructions: Vec<IrInstruction>,
    pub exit: Exit,
}
impl IrBlock {
    pub(super) fn is_plain_return(&self) -> bool {
        let simple = match &self.exit {
            Exit::Return(None) => true,
            Exit::Return(Some(v)) => match &v.expr {
                Expr::LocalVar(_) | Expr::Const(_) | Expr::Null => true,
                // Shared integer locals can be returned as booleans.
                Expr::BinOp(super::BinOp::Ne, lhs, rhs) => {
                    matches!(**lhs, Expr::LocalVar(_)) && matches!(**rhs, Expr::Const(_))
                }
                _ => false,
            },
            _ => false,
        };
        simple
            && self.instructions.iter().all(|op| {
                matches!(
                    op,
                    IrInstruction::Effect(Expr::Monitor { enter: false, .. })
                )
            })
    }
    pub fn is_conditional(&self) -> bool {
        matches!(self.exit, Exit::Branch { .. })
    }
    pub fn expressions(&self) -> impl Iterator<Item = &Expr> {
        self.instructions
            .iter()
            .filter_map(|i| match i {
                IrInstruction::Assign { value, .. } | IrInstruction::Effect(value) => Some(value),
                IrInstruction::Catch(_) | IrInstruction::UninitializedAllocation(_) => None,
            })
            .chain(self.exit.expression())
    }
    pub fn expressions_mut(&mut self) -> impl Iterator<Item = &mut Expr> {
        self.instructions
            .iter_mut()
            .filter_map(|i| match i {
                IrInstruction::Assign { value, .. } | IrInstruction::Effect(value) => Some(value),
                IrInstruction::Catch(_) | IrInstruction::UninitializedAllocation(_) => None,
            })
            .chain(self.exit.expression_mut())
    }
}

/// Half-open interval of protected blocks. The end can be one past the last block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handler {
    pub start: BlockId,
    pub end: BlockId,
    pub target: BlockId,
    pub catch_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodIr {
    pub parameters: Vec<LocalVarExpr>,
    pub blocks: Vec<IrBlock>,
    pub handlers: Vec<Handler>,
}

impl MethodIr {
    /// Trim only after folding, when the graph will be held for a whole shard.
    pub(crate) fn compact(&mut self) {
        self.parameters.shrink_to_fit();
        self.handlers.shrink_to_fit();
        self.blocks.shrink_to_fit();
        for block in &mut self.blocks {
            block.instructions.shrink_to_fit();
        }
    }

    pub(crate) fn needs_outer_bindings(&self) -> bool {
        if !self.handlers.is_empty() {
            return true;
        }
        let mut defined = std::collections::HashSet::new();
        self.blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .any(|i| matches!(i,IrInstruction::Assign{target,..} if !defined.insert(target.slot)))
    }
    pub fn block(&self, id: BlockId) -> &IrBlock {
        &self.blocks[id as usize - 1]
    }
    // The compiler implements synchronized using a catch-all whose only
    // actions are releasing the lock and rethrowing the caught exception.
    // Both are implicit in the source construct. D8 may split the sequence
    // across blocks when the monitor-exit instruction is itself protected.
    fn monitor_rethrow(&self, target: BlockId) -> Option<BlockId> {
        let mut id = target;
        let mut caught = None;
        let mut released = false;
        for _ in 0..3 {
            let block = self.block(id);
            for inst in &block.instructions {
                match inst {
                    IrInstruction::Catch(v) if caught.is_none() => caught = Some(v.slot),
                    IrInstruction::Effect(Expr::Monitor { enter: false, .. })
                        if caught.is_some() && !released =>
                    {
                        released = true
                    }
                    _ => return None,
                }
            }
            match &block.exit {
                Exit::Goto(next) => id = *next,
                Exit::Throw(Expr::LocalVar(v)) => {
                    return (released && caught == Some(v.slot)).then_some(id)
                }
                _ => return None,
            }
        }
        None
    }
    // A DEX try item can only describe the innermost protection. The
    // implicit monitor cleanup rethrows into the surrounding handlers. Link
    // that protection back to the synchronized body before region recovery.
    fn source_handlers(&self) -> std::borrow::Cow<'_, [Handler]> {
        use std::borrow::Cow;
        let cleanup = |h: &Handler| {
            if h.catch_type.is_none() {
                self.monitor_rethrow(h.target)
            } else {
                None
            }
        };
        if !self.handlers.iter().any(|h| cleanup(h).is_some()) {
            return Cow::Borrowed(&self.handlers);
        }
        let groups = self
            .handlers
            .chunk_by(|a, b| (a.start, a.end) == (b.start, b.end))
            .collect::<Vec<_>>();
        if groups
            .windows(2)
            .any(|pair| pair[0][0].end > pair[1][0].start)
        {
            // Class files can have nested ranges already.
            return Cow::Owned(
                self.handlers
                    .iter()
                    .filter(|h| cleanup(h).is_none())
                    .cloned()
                    .collect(),
            );
        }
        let mut result = Vec::<Handler>::new();
        let mut last_start = 0;
        for group in &groups {
            let start = group[0].start;
            let end = group[0].end;
            let mut effective = Vec::new();
            let mut current = *group;
            let mut visited = std::collections::HashSet::new();
            while let Some((last, others)) = current.split_last() {
                effective.extend_from_slice(others);
                let Some(rethrow) = cleanup(last) else {
                    effective.push(last.clone());
                    break;
                };
                if !visited.insert(rethrow) {
                    break;
                }
                let i = groups.partition_point(|items| items[0].end <= rethrow);
                let Some(next) = groups.get(i).filter(|items| items[0].start <= rethrow) else {
                    break;
                };
                current = next;
            }
            if effective.is_empty() {
                continue;
            }
            let prev = &mut result[last_start..];
            // D8 also splits protected regions around early synchronized
            // returns. They introduce no new throwing work in the source.
            if prev.len() == effective.len()
                && prev
                    .iter()
                    .zip(&effective)
                    .all(|(a, b)| a.target == b.target && a.catch_type == b.catch_type)
                && (prev[0].end..start).all(|id| self.block(id).is_plain_return())
            {
                for handler in prev {
                    handler.end = end;
                }
            } else {
                last_start = result.len();
                for mut handler in effective {
                    handler.start = start;
                    handler.end = end;
                    result.push(handler);
                }
            }
        }
        Cow::Owned(result)
    }
    /// Reuse dominators, natural loops and region recovery with semantic edges.
    pub fn structured(&self) -> Option<(StmtArena, StmtId)> {
        let len = u32::try_from(self.blocks.len()).ok()?;
        if len == 0 || len == EXIT_BLOCK {
            return None;
        }
        let mut blocks = Vec::with_capacity(self.blocks.len() + 2);
        let mut entry = BasicBlock::synthetic(ENTRY_BLOCK);
        entry.succs.push(1);
        blocks.push(entry);
        for (index, ir) in self.blocks.iter().enumerate() {
            let id = index as u32 + 1;
            let mut b = BasicBlock::synthetic(id);
            b.start_offset = id;
            b.end_offset = id + 1;
            b.succs = ir.exit.successors();
            if b.succs.iter().any(|id| !(1..=len).contains(id)) {
                return None;
            }
            if b.succs.is_empty() {
                b.succs.push(EXIT_BLOCK);
            }
            blocks.push(b);
        }
        blocks.push(BasicBlock::synthetic(EXIT_BLOCK));
        let mut cfg = Cfg {
            blocks,
            exception_ranges: vec![],
        };
        for id in 0..=len {
            for dest in cfg.block(id).succs.clone() {
                cfg.block_mut(dest).preds.push(id);
            }
        }
        for h in &self.handlers {
            if h.start == 0 || h.start >= h.end || h.end > len + 1 || !(1..=len).contains(&h.target)
            {
                return None;
            }
        }
        for h in self.source_handlers().iter() {
            cfg.exception_ranges.push(ExceptionRange {
                start_pc: h.start,
                end_pc: h.end,
                handler: h.target,
                catch_type: h.catch_type.clone(),
            });
            for id in h.start..h.end {
                if !cfg.block(id).succ_exceptions.contains(&h.target) {
                    cfg.block_mut(id).succ_exceptions.push(h.target);
                    cfg.block_mut(h.target).pred_exceptions.push(id);
                }
            }
        }
        Some(super::recovery::recover_with_options(
            &cfg,
            &DomTree::compute(&cfg),
            Some(self),
            true,
        ))
    }
}

impl MethodIr {
    /// Eliminate one-use temporaries within a block. Only substitute into
    /// the immediately following instruction. Non-trivial producers must be
    /// the first evaluated operand, so exceptions and calls retain their order.
    pub(crate) fn fold_temporaries(&mut self) {
        use std::collections::HashMap;
        let mut uses = HashMap::<u16, usize>::new();
        let mut defs = HashMap::<u16, usize>::new();
        for b in &self.blocks {
            for i in &b.instructions {
                if let IrInstruction::Assign { target, .. } | IrInstruction::Catch(target) = i {
                    *defs.entry(target.slot).or_default() += 1;
                }
            }
            for expr in b.expressions() {
                expr.visit(&mut |e| {
                    if let Expr::LocalVar(v) = e {
                        *uses.entry(v.slot).or_default() += 1;
                    }
                });
            }
        }
        for b in &mut self.blocks {
            let mut out = Vec::new();
            let mut chain = 0;
            let mut fold = |out: &mut Vec<IrInstruction>, expr: &mut Expr| {
                while let Some(IrInstruction::Assign { target, value }) = out.last() {
                    if chain >= 64
                        || uses.get(&target.slot) != Some(&1)
                        || defs.get(&target.slot) != Some(&1)
                    {
                        break;
                    }
                    let pure = matches!(value, Expr::Const(_) | Expr::Null | Expr::LocalVar(_));
                    let mut first = true;
                    let mut replaced = false;
                    expr.visit_mut(&mut |e| {
                        if let Expr::LocalVar(v) = e {
                            if v.slot == target.slot && (pure || first) {
                                *e = value.clone();
                                replaced = true;
                            }
                        }
                        first = false;
                    });
                    if !replaced {
                        break;
                    }
                    out.pop();
                    chain += 1;
                }
            };
            for mut inst in std::mem::take(&mut b.instructions) {
                if let IrInstruction::Assign { value, .. } | IrInstruction::Effect(value) =
                    &mut inst
                {
                    fold(&mut out, value);
                }
                out.push(inst);
            }
            if let Some(expr) = b.exit.expression_mut() {
                fold(&mut out, expr);
            }
            if let Exit::Return(Some(v)) = &mut b.exit {
                if v.ty == JavaType::BOOLEAN {
                    super::stack_sim::coerce_boolean_expression(&mut v.expr);
                    // A shared 0/1 definition may remain in an integer local
                    // after folding. Preserve its other uses and convert only
                    // at the boolean return boundary.
                    if matches!(&v.expr,Expr::LocalVar(local) if local.ty==JavaType::INT) {
                        v.expr = Expr::BinOp(
                            super::BinOp::Ne,
                            Box::new(v.expr.clone()),
                            Box::new(Expr::Const(super::ConstExpr {
                                value: super::ConstValue::Int(0),
                                ty: JavaType::INT,
                            })),
                        );
                    }
                }
            }
            b.instructions = out;
        }
    }
}
