/// Control Flow Graph — the central data structure for analysis.
///
/// `blocks[0]` is always the synthetic ENTRY block.
/// The EXIT block (id = `EXIT_BLOCK`) is always the last element.
use crate::cfg::block::{BasicBlock, BlockId, ExceptionRange, ENTRY_BLOCK, EXIT_BLOCK};

#[derive(Debug)]
pub struct Cfg {
    /// All blocks in build order.  ENTRY = index 0, EXIT = last.
    pub blocks: Vec<BasicBlock>,
    /// Exception ranges attached to this method.
    pub exception_ranges: Vec<ExceptionRange>,
}

impl Cfg {
    /// An empty CFG with only ENTRY and EXIT blocks.
    pub fn empty() -> Self {
        Cfg {
            blocks: vec![
                BasicBlock::synthetic(ENTRY_BLOCK),
                BasicBlock::synthetic(EXIT_BLOCK),
            ],
            exception_ranges: Vec::new(),
        }
    }

    // ── block lookup ───────────────────────────────────────────────────

    pub fn block(&self, id: BlockId) -> &BasicBlock {
        &self.blocks[self.block_index(id)]
    }

    pub fn block_mut(&mut self, id: BlockId) -> &mut BasicBlock {
        let index = self.block_index(id);
        &mut self.blocks[index]
    }

    /// Real block IDs are their indices; EXIT occupies the last element.
    pub(crate) fn block_index(&self, id: BlockId) -> usize {
        if id == EXIT_BLOCK {
            self.blocks.len() - 1
        } else {
            id as usize
        }
    }

    pub fn entry(&self) -> &BasicBlock {
        self.block(ENTRY_BLOCK)
    }
    pub fn exit(&self) -> &BasicBlock {
        self.block(EXIT_BLOCK)
    }

    /// All non-synthetic (real) blocks.
    pub fn real_blocks(&self) -> impl Iterator<Item = &BasicBlock> {
        self.blocks.iter().filter(|b| !b.is_synthetic())
    }

    /// Total number of blocks including synthetic ones.
    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.real_blocks().next().is_none()
    }

    // ── graph traversal ────────────────────────────────────────────────

    /// Reverse post-order traversal starting from ENTRY.
    /// This is the standard order for dataflow analyses.
    pub fn rpo(&self) -> Vec<BlockId> {
        self.traversal(ENTRY_BLOCK, false)
    }

    pub(crate) fn reverse_rpo(&self) -> Vec<BlockId> {
        self.traversal(EXIT_BLOCK, true)
    }

    fn traversal(&self, start: BlockId, reverse: bool) -> Vec<BlockId> {
        let mut result = Vec::with_capacity(self.len());
        let mut visited = vec![false; self.len()];
        let mut pending = vec![(start, false)];
        while let Some((id, expanded)) = pending.pop() {
            if expanded {
                result.push(id);
                continue;
            }
            if std::mem::replace(&mut visited[self.block_index(id)], true) {
                continue;
            }
            pending.push((id, true));
            let block = self.block(id);
            let neighbors = if reverse {
                block.preds.iter().chain(&block.pred_exceptions)
            } else {
                block.succs.iter().chain(&block.succ_exceptions)
            };
            pending.extend(neighbors.rev().map(|&successor| (successor, false)));
        }
        result.reverse();
        result
    }

    // ── statistics ─────────────────────────────────────────────────────

    pub fn edge_count(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| b.succs.len() + b.succ_exceptions.len())
            .sum()
    }

    pub fn instruction_count(&self) -> usize {
        self.blocks.iter().map(|b| b.instructions.len()).sum()
    }

    // ── debug display ──────────────────────────────────────────────────

    pub fn dump(&self) -> String {
        let mut out = String::new();
        for block in &self.blocks {
            if block.id == ENTRY_BLOCK {
                out.push_str("Block ENTRY\n");
            } else if block.id == EXIT_BLOCK {
                out.push_str("Block EXIT\n");
            } else {
                out.push_str(&format!(
                    "Block {} [pc {:#x}..{:#x}] ({} insns)\n",
                    block.id,
                    block.start_offset,
                    block.end_offset,
                    block.instructions.len()
                ));
                for insn in &block.instructions {
                    out.push_str(&format!(
                        "    {:#06x}  {}\n",
                        insn.offset,
                        crate::classfile::opcodes::opc::name(insn.opcode)
                    ));
                }
            }
            if !block.succs.is_empty() {
                out.push_str(&format!("  → succs:  {:?}\n", block.succs));
            }
            if !block.succ_exceptions.is_empty() {
                out.push_str(&format!("  → except: {:?}\n", block.succ_exceptions));
            }
        }
        out
    }
}
