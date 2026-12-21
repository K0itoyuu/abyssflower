//! Branches shared by the stack and register frontends. Targets are block IDs
//! in the originating graph. Exception edges remain separate from normal flow.
use crate::cfg::{BlockId, Cfg};
use crate::classfile::{instruction::InsnKind, opcodes::opc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminator {
    Goto(BlockId),
    Branch {
        taken: BlockId,
        fallthrough: BlockId,
    },
    Switch {
        cases: Vec<(i32, BlockId)>,
        default: BlockId,
    },
    Return,
    Throw,
}

impl Cfg {
    /// Normalize both JVM switch encodings. Duplicate case targets are kept.
    pub fn terminator(&self, id: BlockId) -> Option<Terminator> {
        let block = self.block(id);
        let last = block.last_insn()?;
        let resolve = |delta: i32| {
            let target = last.offset.checked_add_signed(delta)?;
            let blocks = self.blocks.get(1..self.blocks.len().checked_sub(1)?)?;
            blocks
                .binary_search_by_key(&target, |b| b.start_offset)
                .ok()
                .map(|n| blocks[n].id)
        };
        Some(match &last.kind {
            InsnKind::TableSwitch {
                low,
                offsets,
                default_offset,
                ..
            } => Terminator::Switch {
                default: resolve(*default_offset)?,
                cases: offsets
                    .iter()
                    .enumerate()
                    .map(|(i, delta)| Some((low.checked_add(i as i32)?, resolve(*delta)?)))
                    .collect::<Option<_>>()?,
            },
            InsnKind::LookupSwitch {
                pairs,
                default_offset,
            } => Terminator::Switch {
                default: resolve(*default_offset)?,
                cases: pairs
                    .iter()
                    .map(|(key, delta)| Some((*key, resolve(*delta)?)))
                    .collect::<Option<_>>()?,
            },
            _ if last.opcode == opc::athrow => Terminator::Throw,
            _ if (opc::ireturn..=opc::r#return).contains(&last.opcode) => Terminator::Return,
            _ => match block.succs.as_slice() {
                [taken, fallthrough] if block.ends_in_condition() => Terminator::Branch {
                    taken: *taken,
                    fallthrough: *fallthrough,
                },
                [dest] => Terminator::Goto(*dest),
                _ => return None,
            },
        })
    }
}
