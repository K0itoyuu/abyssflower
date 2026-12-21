//! Structured source generation for both frontends. Language-specific symbol
//! resolution and expression spelling are supplied by the calling backend.
use super::IndentWriter;
use crate::ir::{
    BinOp, Exit, Expr, IrInstruction, LocalVarExpr, LoopKind, MethodIr, Stmt, StmtArena, StmtId,
    UnOp,
};
use crate::types::java_type::JavaType;
use std::collections::BTreeMap;

pub(crate) struct Syntax<'a> {
    pub kotlin: bool,
    pub expression: &'a dyn Fn(&Expr) -> String,
    pub type_name: &'a dyn Fn(&JavaType) -> String,
}

struct Writer<'a> {
    ir: &'a MethodIr,
    arena: &'a StmtArena,
    syntax: Syntax<'a>,
    out: IndentWriter,
    monitors: Vec<String>,
    scope: usize,
}

fn negate(e: &Expr) -> Expr {
    if let Expr::UnOp(UnOp::BoolNot, x) = e {
        return *x.clone();
    }
    if let Expr::BinOp(op, x, y) = e {
        let inverse = match op {
            BinOp::Eq => BinOp::Ne,
            BinOp::Ne => BinOp::Eq,
            BinOp::Lt => BinOp::Ge,
            BinOp::Ge => BinOp::Lt,
            BinOp::Gt => BinOp::Le,
            BinOp::Le => BinOp::Gt,
            _ => return Expr::UnOp(UnOp::BoolNot, Box::new(e.clone())),
        };
        return Expr::BinOp(inverse, x.clone(), y.clone());
    }
    Expr::UnOp(UnOp::BoolNot, Box::new(e.clone()))
}

// The arena is a DAG. Count expanded visits before writing any part of a
// method so shared subtrees cannot consume exponential time or output space.
pub(crate) fn excessive_expansion(arena: &StmtArena, root: StmtId) -> bool {
    let mut pending = vec![(root, 0usize)];
    let mut remaining = arena.len().saturating_mul(4).max(128);
    while let Some((id, depth)) = pending.pop() {
        if remaining == 0 || depth > 256 {
            return true;
        }
        remaining -= 1;
        let mut add = |id| pending.push((id, depth + 1));
        match arena.get(id) {
            Stmt::Seq(s) => s.children.iter().copied().for_each(add),
            Stmt::If(s) => {
                add(s.then_branch);
                if let Some(id) = s.else_branch {
                    add(id);
                }
            }
            Stmt::Loop(s) => add(s.body),
            Stmt::Switch(s) => s.arms.iter().for_each(|a| add(a.body)),
            Stmt::TryCatch(s) => {
                add(s.try_body);
                for c in &s.catches {
                    add(c.body);
                }
                if let Some(id) = s.finally_body {
                    add(id);
                }
            }
            Stmt::Synchronized(s) => add(s.body),
            Stmt::Block(_) | Stmt::BreakIf(_) | Stmt::Exit => {}
        }
    }
    false
}
pub(crate) fn render(ir: &MethodIr, syntax: Syntax<'_>, indent: usize) -> Option<String> {
    let (arena, root) = ir.structured()?;
    let dispatch = excessive_expansion(&arena, root);
    let mut w = Writer {
        ir,
        arena: &arena,
        syntax,
        out: IndentWriter::new(4),
        monitors: Vec::new(),
        scope: 0,
    };
    for _ in 0..indent {
        w.out.indent();
    }
    // A phi target belongs to the enclosing scope. Also hoist single writes
    // whose reads are beyond a try boundary or a loop header.
    let mut locals = BTreeMap::new();
    for b in &ir.blocks {
        for inst in &b.instructions {
            if let IrInstruction::Catch(target) = inst {
                if dispatch {
                    locals.entry(target.slot).or_insert(target);
                }
            }
            if let IrInstruction::Assign { target, .. } = inst {
                if !ir.parameters.iter().any(|v| v.slot == target.slot) {
                    locals.entry(target.slot).or_insert(target);
                }
            }
        }
    }
    for v in locals.values() {
        let name = w.name(v);
        let t = (w.syntax.type_name)(&v.ty);
        if dispatch && !w.syntax.kotlin {
            let initial = if v.ty == JavaType::BOOLEAN {
                "false"
            } else if v.ty.is_primitive() {
                "0"
            } else {
                "null"
            };
            w.out.line(&format!("{t} {name} = {initial};"));
        } else if w.syntax.kotlin {
            w.out.line(&format!("var {name}: {t}"));
        } else {
            w.out.line(&format!("{t} {name};"));
        }
    }
    if dispatch {
        w.dispatch()?;
    } else {
        w.scoped_stmt(root, true)?;
    }
    Some(w.out.finish())
}

impl Writer<'_> {
    // Emit an explicit program counter for regions whose shared continuation
    // would be copied repeatedly. Each IR block is written exactly once.
    fn dispatch(&mut self) -> Option<()> {
        let kt = self.syntax.kotlin;
        let render = self.syntax.expression;
        if self
            .ir
            .blocks
            .iter()
            .flat_map(|b| &b.instructions)
            .any(|op| matches!(op, IrInstruction::Effect(Expr::Monitor { .. })))
        {
            return None;
        }
        self.line(if kt {
            "var __block = 1"
        } else {
            "int __block = 1"
        });
        self.out.line("while (true) {");
        self.out.indent();
        self.out.line(if kt {
            "when (__block) {"
        } else {
            "switch (__block) {"
        });
        self.out.indent();
        for (i, block) in self.ir.blocks.iter().enumerate() {
            let id = i as u32 + 1;
            self.out.line(&if kt {
                format!("{id} -> {{")
            } else {
                format!("case {id}: {{")
            });
            self.out.indent();
            let handlers = self
                .ir
                .handlers
                .iter()
                .filter(|h| (h.start..h.end).contains(&id))
                .collect::<Vec<_>>();
            if !handlers.is_empty() {
                self.out.line("try {");
                self.out.indent();
            }
            self.effects(id);
            match &block.exit {
                Exit::Goto(next) => self.line(&format!("__block = {next}")),
                Exit::Branch {
                    condition,
                    taken,
                    fallthrough,
                } => {
                    let test = render(condition);
                    self.line(&if kt {
                        format!("__block = if ({test}) {taken} else {fallthrough}")
                    } else {
                        format!("__block = ({test}) ? {taken} : {fallthrough}")
                    });
                }
                Exit::Return(Some(v)) => self.line(&format!("return {}", render(&v.expr))),
                Exit::Return(None) => self.line("return"),
                Exit::Throw(e) => self.line(&format!("throw {}", render(e))),
                Exit::Switch {
                    selector,
                    cases,
                    default,
                } => {
                    let mode = if kt { "when" } else { "switch" };
                    self.out.line(&format!("{mode} ({}) {{", render(selector)));
                    self.out.indent();
                    for (key, to) in cases {
                        self.out.line(&if kt {
                            format!("{key} -> __block = {to}")
                        } else {
                            format!("case {key}: __block = {to}; break;")
                        });
                    }
                    self.out.line(&if kt {
                        format!("else -> __block = {default}")
                    } else {
                        format!("default: __block = {default};")
                    });
                    self.out.dedent();
                    self.out.line("}");
                }
            }
            if !matches!(block.exit, Exit::Throw(_) | Exit::Return(_)) {
                self.line("continue");
            }
            if !handlers.is_empty() {
                for h in handlers {
                    self.out.dedent();
                    let ty = h
                        .catch_type
                        .as_deref()
                        .unwrap_or("java/lang/Throwable")
                        .replace('/', ".");
                    self.out.line(&if kt {
                        format!("}} catch (__error: {ty}) {{")
                    } else {
                        format!("}} catch ({ty} __error) {{")
                    });
                    self.out.indent();
                    if let Some(IrInstruction::Catch(v)) =
                        self.ir.block(h.target).instructions.first()
                    {
                        self.line(&format!("{} = __error", self.name(v)));
                    }
                    self.line(&format!("__block = {}", h.target));
                    self.line("continue");
                }
                self.out.dedent();
                self.out.line("}");
            }
            self.out.dedent();
            self.out.line("}");
        }
        self.out.line(if kt {
            "else -> error(\"invalid block\")"
        } else {
            "default: throw new AssertionError(__block);"
        });
        self.out.dedent();
        self.out.line("}");
        self.out.dedent();
        self.out.line("}");
        Some(())
    }
    fn name(&self, v: &LocalVarExpr) -> String {
        (self.syntax.expression)(&Expr::LocalVar(v.clone()))
    }
    fn line(&mut self, expr: &str) {
        if self.syntax.kotlin {
            self.out.line(expr)
        } else {
            self.out.line(&format!("{expr};"))
        }
    }
    fn effects(&mut self, id: u32) {
        let render = self.syntax.expression;
        for inst in &self.ir.block(id).instructions {
            match inst {
                IrInstruction::Assign { target, value } => {
                    self.line(&format!("{} = {}", self.name(target), render(value)))
                }
                IrInstruction::Effect(Expr::Monitor { enter, object }) => {
                    let lock = render(object);
                    if *enter {
                        self.out.line(&format!("synchronized ({lock}) {{"));
                        self.out.indent();
                        self.monitors.push(lock);
                    } else if self.monitors.len() > self.scope
                        && self.monitors.last() == Some(&lock)
                    {
                        self.close_monitor();
                    } else if !self.monitors.contains(&lock) {
                        self.out.line("// Unmatched monitor exit");
                    }
                }
                IrInstruction::Effect(e) => self.line(&render(e)),
                IrInstruction::UninitializedAllocation(name) => {
                    self.out.line(&format!(
                        "// Allocation without constructor for {}",
                        name.escape_debug()
                    ));
                }
                IrInstruction::Catch(_) => {}
            }
        }
    }
    fn condition(&self, id: u32, negated: bool) -> Option<String> {
        let Exit::Branch { condition, .. } = &self.ir.block(id).exit else {
            return None;
        };
        Some(if negated {
            (self.syntax.expression)(&negate(condition))
        } else {
            (self.syntax.expression)(condition)
        })
    }
    fn close_monitor(&mut self) {
        self.monitors.pop();
        self.out.dedent();
        self.out.line("}");
    }
    // An exceptional release in a catch arm cannot close its enclosing
    // synchronized block. Only close locks opened in this lexical scope.
    fn scoped_stmt(&mut self, id: StmtId, tail: bool) -> Option<()> {
        let outer = self.scope;
        self.scope = self.monitors.len();
        self.stmt(id, tail)?;
        while self.monitors.len() > self.scope {
            self.close_monitor();
        }
        self.scope = outer;
        Some(())
    }
    fn body(&mut self, id: StmtId) -> Option<()> {
        self.out.indent();
        self.scoped_stmt(id, false)?;
        self.out.dedent();
        Some(())
    }
    fn exception_name(&self, id: StmtId) -> Option<String> {
        let block = match self.arena.get(id) {
            Stmt::Switch(s) => s.switch_block,
            Stmt::If(s) => s.cond_block,
            Stmt::Block(b) => b.block_id,
            Stmt::Seq(s) => return self.exception_name(*s.children.first()?),
            _ => return None,
        };
        match self.ir.block(block).instructions.first()? {
            IrInstruction::Catch(v) => Some(self.name(v)),
            _ => None,
        }
    }
    fn stmt(&mut self, id: StmtId, tail: bool) -> Option<()> {
        let render = self.syntax.expression;
        let kt = self.syntax.kotlin;
        match self.arena.get(id) {
            Stmt::Exit => {}
            Stmt::Block(b) => {
                self.effects(b.block_id);
                match &self.ir.block(b.block_id).exit {
                    Exit::Return(Some(v)) => self.line(&format!("return {}", render(&v.expr))),
                    Exit::Return(None) if !tail => self.line("return"),
                    Exit::Throw(e) => self.line(&format!("throw {}", render(e))),
                    Exit::Switch { .. } => return None,
                    _ => {}
                }
            }
            Stmt::Seq(s) => {
                for (i, c) in s.children.iter().enumerate() {
                    self.stmt(*c, tail && i + 1 == s.children.len())?;
                }
            }
            Stmt::If(s) => {
                self.effects(s.cond_block);
                let test = self.condition(s.cond_block, s.negated)?;
                self.out.line(&format!("if ({test}) {{"));
                self.body(s.then_branch)?;
                if let Some(other) = s.else_branch {
                    self.out.line("} else {");
                    self.body(other)?;
                }
                self.out.line("}");
            }
            Stmt::BreakIf(s) => {
                self.effects(s.cond_block);
                let test = self.condition(s.cond_block, s.negated)?;
                self.line(&format!("if ({test}) break"));
            }
            Stmt::Loop(s) => {
                let test = if s.kind == LoopKind::Infinite {
                    "true".to_string()
                } else {
                    self.condition(s.cond_block, s.cond_negated)?
                };
                if s.kind == LoopKind::DoWhile {
                    self.out.line("do {");
                    self.body(s.body)?;
                    self.line(&format!("}} while ({test})"));
                } else if s.kind == LoopKind::While
                    && !self.ir.block(s.cond_block).instructions.is_empty()
                {
                    self.out.line("while (true) {");
                    self.out.indent();
                    self.effects(s.cond_block);
                    self.line(&format!("if (!({test})) break"));
                    self.stmt(s.body, false)?;
                    self.out.dedent();
                    self.out.line("}");
                } else {
                    self.out.line(&format!("while ({test}) {{"));
                    self.body(s.body)?;
                    self.out.line("}");
                }
            }
            Stmt::Switch(s) => {
                self.effects(s.switch_block);
                let Exit::Switch { selector, .. } = &self.ir.block(s.switch_block).exit else {
                    return None;
                };
                self.out.line(&format!(
                    "{} ({}) {{",
                    if kt { "when" } else { "switch" },
                    render(selector)
                ));
                self.out.indent();
                for arm in s
                    .arms
                    .iter()
                    .filter(|a| a.value.is_some())
                    .chain(s.arms.iter().filter(|a| a.value.is_none()))
                {
                    if kt {
                        let key = arm.value.map_or_else(|| "else".into(), |n| n.to_string());
                        self.out.line(&format!("{key} -> {{"));
                        self.body(arm.body)?;
                        self.out.line("}");
                    } else {
                        let key = arm
                            .value
                            .map_or_else(|| "default".into(), |n| format!("case {n}"));
                        self.out.line(&format!("{key}:"));
                        self.out.indent();
                        self.scoped_stmt(arm.body, false)?;
                        if arm.breaks && !super::stmt_writer::stmt_terminates(self.arena, arm.body)
                        {
                            self.line("break");
                        }
                        self.out.dedent();
                    }
                }
                self.out.dedent();
                self.out.line("}");
            }
            Stmt::TryCatch(s) => {
                self.out.line("try {");
                self.body(s.try_body)?;
                for c in &s.catches {
                    let name = self
                        .exception_name(c.body)
                        .unwrap_or_else(|| "e".to_string());
                    let ty = c
                        .catch_type
                        .as_deref()
                        .unwrap_or("java/lang/Throwable")
                        .replace('/', ".");
                    let arg = if kt {
                        format!("{name}: {ty}")
                    } else {
                        format!("{ty} {name}")
                    };
                    self.out.line(&format!("}} catch ({arg}) {{"));
                    self.body(c.body)?;
                }
                if let Some(finally) = s.finally_body {
                    self.out.line("} finally {");
                    self.body(finally)?;
                }
                self.out.line("}");
            }
            Stmt::Synchronized(_) => return None,
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{Handler, IrBlock};
    fn block(exit: Exit) -> IrBlock {
        IrBlock {
            instructions: vec![],
            exit,
        }
    }
    fn branch(taken: u32, fallthrough: u32) -> IrBlock {
        block(Exit::Branch {
            condition: Expr::Name("flag".into()),
            taken,
            fallthrough,
        })
    }
    fn java(ir: &MethodIr) -> String {
        render(
            ir,
            Syntax {
                kotlin: false,
                expression: &crate::codegen::render_expr,
                type_name: &ToString::to_string,
            },
            0,
        )
        .unwrap()
    }
    #[test]
    fn nested_guards_do_not_duplicate_the_shared_continuation() {
        let mut blocks = Vec::new();
        for _ in 0..12 {
            let start = blocks.len() as u32 + 1;
            blocks.extend([
                branch(start + 3, start + 1),
                branch(start + 3, start + 2),
                block(Exit::Return(None)),
            ]);
        }
        blocks.push(IrBlock {
            instructions: vec![IrInstruction::Effect(Expr::Name("finish()".into()))],
            exit: Exit::Return(None),
        });
        let source = java(&MethodIr {
            blocks,
            handlers: vec![],
            parameters: vec![],
        });
        assert_eq!(source.matches("finish();").count(), 1);
        assert_eq!(source.matches("if (").count(), 24);
    }
    #[test]
    fn shared_arms_have_bounded_output_and_preserve_terminal_paths() {
        // Many paths through each switch share one target. Rendering the
        // nested switches by following every path would emit 8^7 bodies.
        let mut blocks = vec![];
        for id in 1..=7 {
            blocks.push(block(Exit::Switch {
                selector: Expr::Name(format!("tag{id}")),
                cases: (0..8).map(|key| (key, id + 1)).collect(),
                default: 9,
            }));
        }
        blocks.push(block(Exit::Return(None)));
        blocks.push(block(Exit::Throw(Expr::Name("failure".into()))));
        let source = java(&MethodIr {
            blocks,
            handlers: vec![],
            parameters: vec![],
        });
        assert!(source.len() < 16000, "{}", source.len());
        assert_eq!(source.matches("switch (tag").count(), 7);
        assert_eq!(source.matches("return;").count(), 1);
        assert_eq!(source.matches("throw failure;").count(), 1);
    }
    #[test]
    fn dispatch_loop_keeps_returns_and_back_edges() {
        let repeat = |call: &str| IrBlock {
            instructions: vec![IrInstruction::Effect(Expr::Name(call.into()))],
            exit: Exit::Goto(1),
        };
        let ir = MethodIr {
            parameters: vec![],
            handlers: vec![],
            blocks: vec![
                block(Exit::Switch {
                    selector: Expr::Name("readTag()".into()),
                    cases: vec![(0, 2), (8, 3), (16, 4)],
                    default: 5,
                }),
                block(Exit::Return(None)),
                repeat("readFirst()"),
                repeat("readSecond()"),
                branch(1, 6),
                block(Exit::Return(None)),
            ],
        };
        let source = java(&ir);
        assert!(
            source.contains("while (true)") && source.contains("switch (readTag())"),
            "{source}"
        );
        for call in ["readFirst();", "readSecond();"] {
            assert_eq!(source.matches(call).count(), 1, "{source}");
        }
        assert_eq!(source.matches("return;").count(), 2, "{source}");
        assert!(
            source.contains("default:") && source.contains("if (!flag)"),
            "{source}"
        );
    }
    #[test]
    fn a_guard_can_release_and_return_just_outside_the_try_range() {
        let monitor = |enter| {
            IrInstruction::Effect(Expr::Monitor {
                enter,
                object: Box::new(Expr::Name("lock".into())),
            })
        };
        let release = |n| IrBlock {
            instructions: vec![monitor(false)],
            exit: Exit::Return(Some(crate::ir::Value {
                expr: Expr::Const(crate::ir::ConstExpr {
                    value: crate::ir::ConstValue::Int(n),
                    ty: JavaType::INT,
                }),
                ty: JavaType::INT,
            })),
        };
        let source = java(&MethodIr {
            parameters: vec![],
            blocks: vec![
                IrBlock {
                    instructions: vec![monitor(true)],
                    exit: Exit::Goto(2),
                },
                branch(5, 3),
                IrBlock {
                    instructions: vec![IrInstruction::Effect(Expr::Name("work()".into()))],
                    exit: Exit::Goto(4),
                },
                release(1),
                release(0),
                release(-1),
            ],
            handlers: vec![Handler {
                start: 2,
                end: 4,
                target: 6,
                catch_type: Some("java/lang/Exception".into()),
            }],
        });
        assert!(
            source.contains("if (flag)") && source.find("return 0;") < source.find("work();"),
            "{source}"
        );
        assert_eq!(source.matches("return 0;").count(), 1, "{source}");
        assert!(!source.contains("Unmatched monitor"), "{source}");
    }
    #[test]
    fn split_typed_handler_keeps_its_work_inside_the_lock() {
        let monitor = |enter| {
            IrInstruction::Effect(Expr::Monitor {
                enter,
                object: Box::new(Expr::Name("lock".into())),
            })
        };
        let caught = crate::ir::LocalVarExpr {
            slot: 5,
            name: None,
            ty: JavaType::object("java/lang/Exception"),
        };
        let source = java(&MethodIr {
            parameters: vec![],
            blocks: vec![
                IrBlock {
                    instructions: vec![monitor(true)],
                    exit: Exit::Goto(2),
                },
                IrBlock {
                    instructions: vec![IrInstruction::Effect(Expr::Name("work()".into()))],
                    exit: Exit::Goto(3),
                },
                IrBlock {
                    instructions: vec![monitor(false)],
                    exit: Exit::Return(None),
                },
                IrBlock {
                    instructions: vec![IrInstruction::Catch(caught)],
                    exit: Exit::Goto(5),
                },
                IrBlock {
                    instructions: vec![
                        IrInstruction::Effect(Expr::Name("log(var5)".into())),
                        monitor(false),
                    ],
                    exit: Exit::Return(None),
                },
            ],
            handlers: vec![Handler {
                start: 2,
                end: 3,
                target: 4,
                catch_type: Some("java/lang/Exception".into()),
            }],
        });
        assert!(
            source.contains(
                "catch (java.lang.Exception var5) {\n        log(var5);\n        return;"
            ),
            "{source}"
        );
        assert!(!source.contains("Unmatched monitor"), "{source}");
    }
    #[test]
    fn outer_catch_covers_the_critical_section_and_its_continuation() {
        let monitor = |enter| {
            IrInstruction::Effect(Expr::Monitor {
                enter,
                object: Box::new(Expr::Name("lock".into())),
            })
        };
        let exception = crate::ir::LocalVarExpr {
            slot: 3,
            name: None,
            ty: JavaType::object("java/lang/Throwable"),
        };
        let effect = |call: &str| IrInstruction::Effect(Expr::Name(call.into()));
        let outer = |start, end| Handler {
            start,
            end,
            target: 6,
            catch_type: Some("java/lang/Exception".into()),
        };
        let source = java(&MethodIr {
            parameters: vec![],
            blocks: vec![
                IrBlock {
                    instructions: vec![monitor(true)],
                    exit: Exit::Goto(2),
                },
                IrBlock {
                    instructions: vec![effect("underLock()"), monitor(false)],
                    exit: Exit::Goto(3),
                },
                IrBlock {
                    instructions: vec![effect("afterLock()")],
                    exit: Exit::Return(None),
                },
                IrBlock {
                    instructions: vec![IrInstruction::Catch(exception.clone()), monitor(false)],
                    exit: Exit::Goto(5),
                },
                block(Exit::Throw(Expr::LocalVar(exception))),
                IrBlock {
                    instructions: vec![effect("onError()")],
                    exit: Exit::Return(None),
                },
            ],
            handlers: vec![
                outer(1, 2),
                Handler {
                    start: 2,
                    end: 3,
                    target: 4,
                    catch_type: None,
                },
                outer(3, 4),
                outer(5, 6),
            ],
        });
        assert!(
            source.contains("synchronized (lock) {\n        underLock();\n    }\n    afterLock();"),
            "{source}"
        );
        assert_eq!(source.matches("catch (").count(), 1, "{source}");
        assert!(!source.contains("Unmatched monitor"), "{source}");
    }
    #[test]
    fn catch_header_dispatches_before_the_normal_continuation() {
        let effect = |call: &str, next| IrBlock {
            instructions: vec![IrInstruction::Effect(Expr::Name(call.into()))],
            exit: Exit::Goto(next),
        };
        let mut handler = block(Exit::Switch {
            selector: Expr::Name("tag".into()),
            cases: vec![(3, 3)],
            default: 4,
        });
        handler
            .instructions
            .push(IrInstruction::Catch(crate::ir::LocalVarExpr {
                slot: 6,
                name: None,
                ty: JavaType::object("java/lang/NumberFormatException"),
            }));
        let source = java(&MethodIr {
            parameters: vec![],
            blocks: vec![
                effect("parse()", 5),
                handler,
                effect("rotate()", 5),
                effect("reset()", 5),
                IrBlock {
                    instructions: vec![IrInstruction::Effect(Expr::Name("finish()".into()))],
                    exit: Exit::Return(None),
                },
            ],
            handlers: vec![Handler {
                start: 1,
                end: 2,
                target: 2,
                catch_type: Some("java/lang/NumberFormatException".into()),
            }],
        });
        assert!(
            source.contains("catch (java.lang.NumberFormatException var6)"),
            "{source}"
        );
        assert!(
            source.contains("switch (tag)") && source.contains("case 3:"),
            "{source}"
        );
        assert_eq!(source.matches("finish();").count(), 1, "{source}");
        assert!(source.contains("\n}\nfinish();"), "{source}");
    }
    #[test]
    fn protected_switch_retains_the_dispatch_and_catch() {
        let ir = MethodIr {
            parameters: vec![],
            blocks: vec![
                block(Exit::Switch {
                    selector: Expr::Name("tag".into()),
                    cases: vec![(3, 2)],
                    default: 3,
                }),
                block(Exit::Return(None)),
                block(Exit::Return(None)),
                block(Exit::Throw(Expr::Name("e".into()))),
            ],
            handlers: vec![Handler {
                start: 1,
                end: 4,
                target: 4,
                catch_type: Some("java/lang/Exception".into()),
            }],
        };
        let source = java(&ir);
        assert!(
            source.contains("switch (tag)")
                && source.contains("case 3:")
                && source.contains("catch (java.lang.Exception e)"),
            "{source}"
        );
    }
}
