//! Remove temporary register spills before JVM expression recovery. Store and
//! load pairs can cross a forward goto only if every definition flows straight
//! to the same use. A zero-test which forwards its subject becomes dup/ifnonnull.
use crate::classfile::{
    constant_pool::CpEntry,
    instruction::{InsnKind as K, Instruction},
    opcodes::opc as j,
};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Default)]
struct Accesses {
    reads: Vec<usize>,
    writes: Vec<usize>,
}

pub(super) fn stackify(
    code: &mut Vec<Instruction>,
    labels: &mut HashMap<usize, u32>,
    end: u32,
    pool: &[CpEntry],
) {
    let mut access = BTreeMap::<u16, Accesses>::new();
    let mut targets = HashSet::new();
    for (idx, insn) in code.iter().enumerate() {
        match insn.kind {
            K::LocalVar { index } if insn.opcode >= j::istore => {
                access.entry(index).or_default().writes.push(idx)
            }
            K::LocalVar { index } => access.entry(index).or_default().reads.push(idx),
            K::Branch { offset } => {
                if let Some(pc) = labels.get(&(offset as usize)) {
                    targets.insert(*pc);
                }
            }
            K::LookupSwitch {
                default_offset,
                ref pairs,
            } => {
                for offset in pairs.iter().map(|p| p.1).chain([default_offset]) {
                    if let Some(pc) = labels.get(&(offset as usize)) {
                        targets.insert(*pc);
                    }
                }
            }
            _ => {}
        }
    }
    let mut removed = HashSet::new();
    let mut pop_after = HashSet::new();
    for a in access.values() {
        let [w] = a.writes[..] else { continue };
        if w == 0 || a.reads.is_empty() || targets.contains(&code[w].offset) {
            continue;
        }
        let constant = code[w - 1].clone();
        if matches!(constant.opcode, j::aconst_null | j::ldc_w | j::ldc2_w)
            && a.reads.iter().all(|&r| r > w)
        {
            removed.extend([w - 1, w]);
            for &r in &a.reads {
                code[r].opcode = constant.opcode;
                code[r].kind = constant.kind.clone();
            }
        }
    }
    // With SSA slots, two adjacent single-use results can stay on the stack
    // when the consumer reads them in evaluation order. Restrict the second
    // producer to a zero-argument static call with no alternate incoming edge.
    let singleton = |i: usize, r: usize| match code[i].kind {
        K::LocalVar { index } => access
            .get(&index)
            .is_some_and(|a| a.writes == [i] && a.reads == [r]),
        _ => false,
    };
    let active = (0..code.len())
        .filter(|n| !removed.contains(n))
        .collect::<Vec<_>>();
    for w in active.windows(5) {
        let [a, call, b, x, y] = [w[0], w[1], w[2], w[3], w[4]];
        let K::Invoke { index, .. } = code[call].kind else {
            continue;
        };
        if code[call].opcode == j::invokestatic
            && singleton(a, x)
            && singleton(b, y)
            && !w.iter().any(|&i| targets.contains(&code[i].offset))
            && matches!(pool.get(usize::from(index).wrapping_sub(1)),Some(CpEntry::Methodref(m)) if m.descriptor.starts_with("()"))
        {
            removed.extend([a, b, x, y]);
        }
    }
    let dest = |insn: &Instruction| match insn.kind {
        K::Branch { offset } => labels.get(&(offset as usize)).copied(),
        _ => None,
    };
    for a in access.values() {
        if a.writes.is_empty() || a.writes.iter().any(|i| removed.contains(i)) {
            continue;
        }
        let elvis = match a.reads[..] {
            [_] => false,
            [r, last]
                if code[r].opcode == j::aload
                    && code[r + 1].opcode == j::ifnonnull
                    && dest(&code[r + 1]) == Some(code[last].offset) =>
            {
                true
            }
            _ => continue,
        };
        if !a.writes.iter().all(|&w| {
            let mut n = w + 1;
            while removed.contains(&n) {
                n += 1;
            }
            a.reads.contains(&n)
                || code.get(n).is_some_and(|insn| {
                    insn.opcode == j::goto
                        && a.reads
                            .iter()
                            .any(|&r| w < r && dest(insn) == Some(code[r].offset))
                })
        }) {
            continue;
        }
        removed.extend(a.writes.iter().copied());
        if elvis {
            let r = a.reads[0];
            code[r].opcode = j::dup;
            code[r].kind = K::NoOperand;
            pop_after.insert(r + 1);
            removed.insert(a.reads[1]);
        } else {
            removed.insert(a.reads[0]);
        }
    }
    let mut mapping = HashMap::new();
    let mut pc = 0;
    for (idx, mut insn) in std::mem::take(code).into_iter().enumerate() {
        mapping.insert(insn.offset, pc);
        if removed.contains(&idx) {
            continue;
        }
        insn.offset = pc;
        pc += insn.kind.encoded_length(insn.opcode, pc) as u32;
        code.push(insn);
        if pop_after.contains(&idx) {
            code.push(Instruction {
                offset: pc,
                opcode: j::pop,
                kind: K::NoOperand,
                wide: false,
            });
            pc += 1;
        }
    }
    mapping.insert(end, pc);
    for value in labels.values_mut() {
        *value = mapping[value];
    }
}
