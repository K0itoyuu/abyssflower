//! Translate the operand stack to values and explicit transfers at block edges.
use super::{
    Exit, Expr, Handler, IrBlock, IrInstruction, LocalVarExpr, MethodIr, Terminator, Value,
};
use crate::cfg::{builder, Cfg, EXIT_BLOCK};
use crate::classfile::{member::Method, opcodes::opc};
use crate::codegen::render_context::{render_branch_condition, RenderContext};
use crate::types::descriptor::MethodDescriptor;
use crate::ClassFile;

impl MethodIr {
    /// Methods without code or with inconsistent verifier states have no body.
    pub fn from_jvm(class: &ClassFile, method: &Method) -> Option<Self> {
        let code = method.code()?;
        let cfg = builder::build(code);
        let ctx =
            RenderContext::for_method(code, class, method.is_static(), &method.descriptor, &[])
                .with_cfg_entries(&cfg);
        Self::lift_stack(&cfg, &ctx, method)
    }

    pub(crate) fn lift_stack(cfg: &Cfg, ctx: &RenderContext<'_>, method: &Method) -> Option<Self> {
        let descriptor = MethodDescriptor::parse(&method.descriptor).ok()?;
        let mut slot = u16::from(!method.is_static());
        let mut parameters = vec![];
        for ty in descriptor.params {
            let name = ctx
                .local_types
                .iter()
                .find(|p| p.0 == slot)
                .and_then(|p| p.2.clone());
            parameters.push(LocalVarExpr {
                slot,
                ty: ty.clone(),
                name,
            });
            slot = slot.checked_add(ty.stack_size() as u16)?;
        }
        let mut blocks = vec![];
        let boundary = |pc| {
            cfg.real_blocks()
                .find(|b| b.start_offset >= pc)
                .map_or(cfg.blocks.len() as u32 - 1, |b| b.id)
        };
        let handlers = cfg
            .exception_ranges
            .iter()
            .map(|r| Handler {
                start: boundary(r.start_pc),
                end: boundary(r.end_pc),
                target: r.handler,
                catch_type: r.catch_type.clone(),
            })
            .collect();
        // Each depth shared by incoming edges is a mutable join local. A handler
        // instead binds its exception on entry. Never splice predecessor trees
        // into the next block, which would repeat side effects at a diamond.
        let transfer = |depth: usize, value: &Value| {
            Some(LocalVarExpr {
                slot: ctx
                    .code
                    .max_locals
                    .checked_add(u16::try_from(depth).ok()?)?,
                ty: value.ty.clone(),
                name: None,
            })
        };
        for b in cfg.real_blocks() {
            let mut state = ctx.block_entry(b.id);
            let handler = !b.pred_exceptions.is_empty();
            if !handler {
                for (n, v) in state.stack.iter_mut().enumerate() {
                    v.expr = Expr::LocalVar(transfer(n, v)?);
                }
            }
            let mut result = ctx.simulate_state(&b.instructions, &state);
            if !result.errors.is_empty() {
                return None;
            }
            let stack = &mut result.stack_out;
            let exit = match cfg.terminator(b.id)? {
                Terminator::Goto(id) if id != EXIT_BLOCK => Exit::Goto(id),
                Terminator::Goto(_) => return None,
                Terminator::Branch { taken, fallthrough } => {
                    let op = b.last_insn()?.opcode;
                    let condition = render_branch_condition(op, stack)?;
                    let arity = if (opc::if_icmpeq..=opc::if_acmpne).contains(&op) {
                        2
                    } else {
                        1
                    };
                    stack.truncate(stack.len().checked_sub(arity)?);
                    Exit::Branch {
                        condition,
                        taken,
                        fallthrough,
                    }
                }
                Terminator::Switch { cases, default } => Exit::Switch {
                    selector: stack.pop()?.expr,
                    cases,
                    default,
                },
                Terminator::Return => {
                    let Expr::Return(value) = result.stmts.pop()? else {
                        return None;
                    };
                    Exit::Return(value.map(|v| Value {
                        expr: *v,
                        ty: descriptor.return_type.clone(),
                    }))
                }
                Terminator::Throw => {
                    let Expr::Throw(value) = result.stmts.pop()? else {
                        return None;
                    };
                    Exit::Throw(*value)
                }
            };
            let mut instructions = vec![];
            for expr in result.stmts {
                match expr {
                    Expr::Assign { lhs, rhs } if matches!(*lhs, Expr::LocalVar(_)) => {
                        let Expr::LocalVar(target) = *lhs else {
                            unreachable!()
                        };
                        if handler && matches!(&*rhs,Expr::LocalVar(v) if v.slot==u16::MAX) {
                            instructions.push(IrInstruction::Catch(target));
                        } else {
                            instructions.push(IrInstruction::Assign {
                                target,
                                value: *rhs,
                            });
                        }
                    }
                    effect => instructions.push(IrInstruction::Effect(effect)),
                }
            }
            // Parallel copies may swap or duplicate inputs. Save nontrivial
            // overlapping transfers before writing any of the next edge's locals.
            let mut copies = vec![];
            for (n, value) in stack.iter().enumerate() {
                let target = transfer(n, value)?;
                if matches!(&value.expr,Expr::LocalVar(v) if *v==target) {
                    continue;
                }
                let mut expr = value.expr.clone();
                if !state.stack.is_empty() && stack.len() > 1 {
                    let tmp = LocalVarExpr {
                        slot: target.slot.checked_add(ctx.code.max_stack)?,
                        ..target.clone()
                    };
                    instructions.push(IrInstruction::Assign {
                        target: tmp.clone(),
                        value: expr,
                    });
                    expr = Expr::LocalVar(tmp);
                }
                copies.push(IrInstruction::Assign {
                    target,
                    value: expr,
                });
            }
            instructions.extend(copies);
            blocks.push(IrBlock { instructions, exit });
        }
        Some(Self {
            parameters,
            blocks,
            handlers,
        })
    }
}
