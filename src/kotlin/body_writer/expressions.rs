//! Recover expression-valued branches directly from their operand stacks.

use super::*;
use crate::cfg::{BlockId, Cfg, PostDomTree, EXIT_BLOCK};
use crate::codegen::render_context::{render_branch_condition, BlockEntryState};
use crate::ir::stack_sim::SlotInfo;

pub(super) fn render_expression_method(
    context: &RenderContext<'_>,
    cfg: &Cfg,
    indent: usize,
) -> Option<String> {
    if !context.code.exception_table.is_empty()
        || cfg.real_blocks().any(|block| {
            block.succs.iter().any(|next| {
                *next != EXIT_BLOCK && cfg.block(*next).start_offset <= block.start_offset
            })
        })
    {
        return None;
    }
    let entry = *cfg.entry().succs.first()?;
    let state = context.block_entry(entry);
    let joins = cfg
        .real_blocks()
        .any(|block| block.succs.len() == 2)
        .then(|| PostDomTree::compute(cfg));
    let (prefix, RecoveredValue::Return(value)) =
        recover_value(context, cfg, joins.as_ref(), entry, state, None, true)?
    else {
        return None;
    };
    let mut writer = IndentWriter::new(4);
    for _ in 0..indent {
        writer.indent();
    }
    kt_emit_stmts(&prefix, context, &mut writer);
    writer.line(&format!("return {}", kt_render_expr(&value)));
    Some(writer.finish())
}

enum RecoveredValue {
    Return(Expr),
    Stack(Vec<SlotInfo>),
}

fn discardable_condition(expression: &Expr) -> bool {
    match expression {
        Expr::Const(_) | Expr::LocalVar(_) | Expr::Null | Expr::This(_) => true,
        Expr::BinOp(operator, left, right) => {
            !matches!(operator, BinOp::Div | BinOp::Rem)
                && discardable_condition(left)
                && discardable_condition(right)
        }
        Expr::UnOp(_, value) => discardable_condition(value),
        _ => false,
    }
}

fn conditional_value(
    condition: &Expr,
    taken: Expr,
    fallthrough: Expr,
    subject: Option<&Expr>,
    opcode: u8,
) -> Expr {
    if opcode == opc::ifnonnull && subject == Some(&taken) {
        Expr::Coalesce {
            value: Box::new(taken),
            fallback: Box::new(fallthrough),
        }
    } else if opcode == opc::ifnull && subject == Some(&fallthrough) {
        Expr::Coalesce {
            value: Box::new(fallthrough),
            fallback: Box::new(taken),
        }
    } else {
        Expr::Ternary {
            cond: TernaryCondition::Expression(Box::new(condition.clone())),
            then_expr: Box::new(taken),
            else_expr: Box::new(fallthrough),
        }
    }
}

fn recover_value(
    context: &RenderContext<'_>,
    cfg: &Cfg,
    joins: Option<&PostDomTree>,
    block_id: BlockId,
    state: BlockEntryState,
    stop: Option<BlockId>,
    allow_prefix: bool,
) -> Option<(Vec<Expr>, RecoveredValue)> {
    if Some(block_id) == stop {
        return Some((vec![], RecoveredValue::Stack(state.stack)));
    }
    let block = cfg.block(block_id);
    let result = context.simulate_state(&block.instructions, &state);
    let mut prefix = Vec::new();
    for statement in result.stmts {
        match statement {
            Expr::Return(Some(value)) => return Some((prefix, RecoveredValue::Return(*value))),
            Expr::Throw(value) => {
                return Some((prefix, RecoveredValue::Return(Expr::Throw(value))))
            }
            statement if kt_render_expr(&statement).is_empty() => {}
            statement if allow_prefix => prefix.push(statement),
            _ => return None,
        }
    }
    let last = block.last_insn()?;
    let mut stack = result.stack_out;
    if is_conditional_branch(last.opcode) {
        let mut condition = render_branch_condition(last.opcode, &stack)?;
        if let Expr::BinOp(_, left, right) = &mut condition {
            if let [.., lhs, rhs] = stack.as_slice() {
                if lhs.ty == crate::types::java_type::JavaType::CHAR {
                    if let Expr::Const(constant) = right.as_mut() {
                        constant.ty = crate::types::java_type::JavaType::CHAR;
                    }
                }
                if rhs.ty == crate::types::java_type::JavaType::CHAR {
                    if let Expr::Const(constant) = left.as_mut() {
                        constant.ty = crate::types::java_type::JavaType::CHAR;
                    }
                }
            }
        }
        let operands = if matches!(last.opcode, opc::if_icmpeq..=opc::if_acmpne) {
            2
        } else {
            1
        };
        stack.truncate(stack.len().checked_sub(operands)?);
        let duplicated_null_check = block
            .instructions
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|instruction| instruction.opcode == opc::dup);
        let branch_state = |next, known_null| {
            let mut state = context.block_entry(next);
            state.stack = stack.clone();
            if duplicated_null_check && known_null {
                state.stack.last_mut().unwrap().expr = Expr::Null;
            }
            state
        };
        // Recover each arm only as far as its join. The continuation is then
        // simulated once with a merged value, rather than once for every path.
        let join = joins
            .and_then(|joins| joins.immediately_post_dominates(block_id))
            .filter(|join| *join != EXIT_BLOCK);
        let (_, taken) = recover_value(
            context,
            cfg,
            joins,
            block.succs[0],
            branch_state(block.succs[0], last.opcode == opc::ifnull),
            join.or(stop),
            false,
        )?;
        let (_, fallthrough) = recover_value(
            context,
            cfg,
            joins,
            block.succs[1],
            branch_state(block.succs[1], last.opcode == opc::ifnonnull),
            join.or(stop),
            false,
        )?;
        let subject = duplicated_null_check
            .then(|| stack.last().map(|slot| &slot.expr))
            .flatten();
        return match (taken, fallthrough) {
            (RecoveredValue::Return(taken), RecoveredValue::Return(fallthrough)) => Some((
                prefix,
                RecoveredValue::Return(conditional_value(
                    &condition,
                    taken,
                    fallthrough,
                    subject,
                    last.opcode,
                )),
            )),
            (RecoveredValue::Stack(taken), RecoveredValue::Stack(fallthrough)) => {
                if taken.len() != fallthrough.len() {
                    return None;
                }
                let differences = taken
                    .iter()
                    .zip(&fallthrough)
                    .filter(|(left, right)| left.expr != right.expr)
                    .count();
                // Multiple phis would evaluate the condition multiple times.
                if differences > 1 {
                    return None;
                }
                if differences == 0 && !discardable_condition(&condition) {
                    return None;
                }
                let merged = taken
                    .into_iter()
                    .zip(fallthrough)
                    .map(|(mut taken, fallthrough)| {
                        if taken.expr != fallthrough.expr {
                            taken.expr = conditional_value(
                                &condition,
                                taken.expr,
                                fallthrough.expr,
                                subject,
                                last.opcode,
                            );
                        }
                        taken
                    })
                    .collect();
                let join = join?;
                if Some(join) == stop {
                    return Some((prefix, RecoveredValue::Stack(merged)));
                }
                let mut state = context.block_entry(join);
                state.stack = merged;
                let (continuation, value) =
                    recover_value(context, cfg, joins, join, state, stop, allow_prefix)?;
                prefix.extend(continuation);
                Some((prefix, value))
            }
            _ => None,
        };
    }
    let [next] = block.succs.as_slice() else {
        return None;
    };
    if *next == EXIT_BLOCK {
        return None;
    }
    let mut next_state = context.block_entry(*next);
    next_state.stack = stack;
    let (statements, value) =
        recover_value(context, cfg, joins, *next, next_state, stop, allow_prefix)?;
    prefix.extend(statements);
    Some((prefix, value))
}

pub(super) fn render_null_expression(
    cond: &Expr,
    then_expr: &Expr,
    else_expr: &Expr,
) -> Option<String> {
    let Expr::BinOp(operator @ (BinOp::Eq | BinOp::Ne), subject, null) = cond else {
        return None;
    };
    if !matches!(null.as_ref(), Expr::Null) {
        return None;
    }
    let (nonnull, fallback) = if *operator == BinOp::Ne {
        (then_expr, else_expr)
    } else {
        (else_expr, then_expr)
    };
    if matches!(subject.as_ref(), Expr::Null) {
        return Some(kt_render_expr(fallback));
    }
    if nonnull == subject.as_ref()
        && matches!(
            subject.as_ref(),
            Expr::LocalVar(_) | Expr::This(_) | Expr::Name(_) | Expr::Const(_)
        )
    {
        return Some(format!(
            "{} ?: {}",
            kt_render_expr_prec(subject, 12),
            kt_render_expr(fallback)
        ));
    }
    if matches!(fallback, Expr::Null) {
        match nonnull {
            Expr::Invoke {
                kind,
                owner,
                name,
                descriptor,
                object: Some(receiver),
                args,
            } if receiver == subject => {
                let placeholder = Expr::Name("__receiver".into());
                let call =
                    kt_render_invoke(kind, owner, name, descriptor, Some(&placeholder), args);
                let suffix = call.strip_prefix("__receiver.")?;
                return Some(format!("{}?.{suffix}", kt_render_expr_prec(subject, 0)));
            }
            Expr::Field {
                name,
                object: Some(receiver),
                ..
            } if receiver == subject => {
                return Some(format!(
                    "{}?.{}",
                    kt_render_expr_prec(subject, 0),
                    kotlin_identifier(name)
                ));
            }
            _ => {}
        }
    }
    None
}
