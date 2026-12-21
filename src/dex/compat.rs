//! Scheduling adapter for legacy Kotlin pattern matchers and class inspection.
//! Consumes semantic values and block IDs. No access to Dalvik instructions.
use super::invalid;
use crate::{
    classfile::{
        attribute::{Attribute, CodeAttribute, ExceptionHandler, LocalVariable},
        constant_pool::{CpEntry, MemberRef},
        instruction::{InsnKind as K, Instruction},
        opcodes::opc as j,
    },
    ir::{
        BinOp, CastKind, ConstValue as C, Exit, Expr, FieldDir, InvokeKind, IrInstruction as Inst,
        MethodIr, NewKind, UnOp,
    },
    types::{descriptor::MethodDescriptor, java_type::JavaType as T},
    Result,
};
use std::collections::HashMap;
fn kind(t: &T) -> u8 {
    if t.is_reference() || t.is_array() {
        4
    } else if *t == T::LONG {
        1
    } else if *t == T::FLOAT {
        2
    } else if *t == T::DOUBLE {
        3
    } else {
        0
    }
}
fn component(t: &T) -> u8 {
    if *t == T::BYTE || *t == T::BOOLEAN {
        5
    } else if *t == T::CHAR {
        6
    } else if *t == T::SHORT {
        7
    } else {
        kind(t)
    }
}
fn class_name(t: &T) -> String {
    if t.is_array() {
        t.to_descriptor()
    } else {
        t.class_name().into()
    }
}
struct Schedule<'a> {
    pool: &'a mut Vec<CpEntry>,
    code: Vec<Instruction>,
    labels: HashMap<usize, u32>,
    pc: u32,
}
impl Schedule<'_> {
    fn index(&mut self, entry: CpEntry) -> Result<u16> {
        let index = u16::try_from(self.pool.len() + 1)
            .map_err(|_| invalid("class has too many constants"))?;
        self.pool.push(entry);
        Ok(index)
    }
    fn emit(&mut self, opcode: u8, kind: K) {
        let offset = self.pc;
        self.pc += kind.encoded_length(opcode, offset) as u32;
        self.code.push(Instruction {
            offset,
            opcode,
            wide: false,
            kind,
        });
    }
    fn op(&mut self, opcode: u8) {
        self.emit(opcode, K::NoOperand);
    }
    fn literal(&mut self, entry: CpEntry) -> Result<()> {
        let wide = matches!(entry, CpEntry::Long(_) | CpEntry::Double(_));
        let index = self.index(entry)?;
        self.emit(if wide { j::ldc2_w } else { j::ldc_w }, K::Ldc { index });
        Ok(())
    }

    fn class(&mut self, opcode: u8, t: &T) -> Result<()> {
        let index = self.index(CpEntry::Class(class_name(t).into()))?;
        self.emit(opcode, K::Cp { index });
        Ok(())
    }
    fn call(&mut self, kind: InvokeKind, owner: &str, name: &str, desc: &str) -> Result<T> {
        let target = MemberRef {
            class_name: owner.into(),
            name: name.into(),
            descriptor: desc.into(),
        };
        let index = self.index(if kind == InvokeKind::Interface {
            CpEntry::InterfaceMethodref(target)
        } else {
            CpEntry::Methodref(target)
        })?;
        let opcode = match kind {
            InvokeKind::Special => j::invokespecial,
            InvokeKind::Static => j::invokestatic,
            InvokeKind::Interface => j::invokeinterface,
            _ => j::invokevirtual,
        };
        let md = MethodDescriptor::parse(desc)?;
        let count = u8::from(kind != InvokeKind::Static).saturating_add(
            md.params
                .iter()
                .map(T::stack_size)
                .fold(0, u8::saturating_add),
        );
        self.emit(opcode, K::Invoke { index, count });
        Ok(md.return_type)
    }
    fn expr(&mut self, e: &Expr) -> Result<T> {
        Ok(match e {
            Expr::LocalVar(v) => {
                self.emit(j::iload + kind(&v.ty), K::LocalVar { index: v.slot });
                v.ty.clone()
            }
            Expr::Null => {
                self.op(j::aconst_null);
                T::NULL
            }
            Expr::Const(c) => {
                self.literal(match &c.value {
                    C::Int(n) => CpEntry::Integer(*n),
                    C::Long(n) => CpEntry::Long(*n),
                    C::Float(n) => CpEntry::Float(*n),
                    C::Double(n) => CpEntry::Double(*n),
                    C::StringRef(s) => CpEntry::String(s.clone()),
                    C::ClassRef(s) => CpEntry::Class(s.clone()),
                    C::Null => return self.expr(&Expr::Null),
                })?;
                c.ty.clone()
            }
            Expr::BinOp(op, x, y) => {
                let t = self.expr(x)?;
                self.expr(y)?;
                let base = match op {
                    BinOp::Add => j::iadd,
                    BinOp::Sub => j::isub,
                    BinOp::Mul => j::imul,
                    BinOp::Div => j::idiv,
                    BinOp::Rem => j::irem,
                    BinOp::And => j::iand,
                    BinOp::Or => j::ior,
                    BinOp::Xor => j::ixor,
                    BinOp::Shl => j::ishl,
                    BinOp::Shr => j::ishr,
                    BinOp::Ushr => j::iushr,
                    BinOp::LCmp => j::lcmp,
                    BinOp::FCmpL => j::fcmpl,
                    BinOp::FCmpG => j::fcmpg,
                    BinOp::DCmpL => j::dcmpl,
                    BinOp::DCmpG => j::dcmpg,
                    _ => return Err(invalid("unexpected comparison value")),
                };
                if base >= j::lcmp {
                    self.op(base);
                    T::INT
                } else {
                    self.op(base + kind(&t));
                    t
                }
            }
            Expr::UnOp(op, x) => {
                let t = self.expr(x)?;
                if *op == UnOp::BitNot {
                    if t == T::LONG {
                        self.literal(CpEntry::Long(-1))?;
                    } else {
                        self.op(j::iconst_m1);
                    }
                    self.op(j::ixor + kind(&t));
                } else {
                    self.op(j::ineg + kind(&t));
                }
                t
            }
            Expr::Cast(cast, t, x) => {
                self.expr(x)?;
                if *cast == CastKind::CheckCast {
                    self.class(j::checkcast, t)?;
                } else {
                    self.op(j::i2l + *cast as u8);
                }
                t.clone()
            }
            Expr::InstanceOf(x, t) => {
                self.expr(x)?;
                self.class(j::instanceof, t)?;
                T::BOOLEAN
            }
            Expr::ArrayLength(x) => {
                self.expr(x)?;
                self.op(j::arraylength);
                T::INT
            }
            Expr::ArrayLoad {
                array,
                index,
                elem_type,
            } => {
                self.expr(array)?;
                self.expr(index)?;
                self.op(j::iaload + component(elem_type));
                elem_type.clone()
            }
            Expr::ArrayStore {
                array,
                index,
                value,
            } => {
                let array = self.expr(array)?;
                self.expr(index)?;
                let t = self.expr(value)?;
                let comp = if array.is_array() {
                    component(&array.clone().with_dims(array.array_dim - 1))
                } else {
                    component(&t)
                };
                self.op(j::iastore + comp);
                T::VOID
            }
            Expr::NewArray {
                kind,
                type_,
                dimensions,
                initializer,
            } => {
                for x in dimensions {
                    self.expr(x)?;
                }
                match kind {
                    NewKind::PrimitiveArray { atype } => {
                        self.emit(j::newarray, K::NewArray { atype: *atype })
                    }
                    _ => self.class(j::anewarray, type_)?,
                }
                if let Some(init) = initializer {
                    for (i, x) in init.iter().enumerate() {
                        self.op(j::dup);
                        self.literal(CpEntry::Integer(i as i32))?;
                        self.expr(x)?;
                        self.op(j::iastore + component(type_));
                    }
                }
                type_.clone().array_of()
            }
            Expr::Field {
                dir,
                owner,
                name,
                descriptor,
                object,
                value,
            } => {
                let index = self.index(CpEntry::Fieldref(MemberRef {
                    class_name: owner.as_str().into(),
                    name: name.as_str().into(),
                    descriptor: descriptor.as_str().into(),
                }))?;
                for x in object.iter().chain(value) {
                    self.expr(x)?;
                }
                self.emit(
                    match (dir, object.is_some()) {
                        (FieldDir::Get, false) => j::getstatic,
                        (FieldDir::Get, true) => j::getfield,
                        (FieldDir::Put, false) => j::putstatic,
                        (FieldDir::Put, true) => j::putfield,
                    },
                    K::Cp { index },
                );
                if *dir == FieldDir::Put {
                    T::VOID
                } else {
                    crate::types::descriptor::parse_field_descriptor(descriptor)?.0
                }
            }
            Expr::Invoke {
                kind,
                owner,
                name,
                descriptor,
                object,
                args,
            } => {
                if let Some(x) = object {
                    self.expr(x)?;
                }
                for x in args {
                    self.expr(x)?;
                }
                self.call(*kind, owner, name, descriptor)?
            }
            Expr::InvokeDynamic {
                name,
                descriptor,
                bootstrap_index,
                args,
                ..
            } => {
                for x in args {
                    self.expr(x)?;
                }
                let index = self.index(CpEntry::InvokeDynamic {
                    bootstrap_attr_index: *bootstrap_index,
                    name: name.as_str().into(),
                    descriptor: descriptor.as_str().into(),
                })?;
                self.emit(j::invokedynamic, K::InvokeDynamic { index });
                MethodDescriptor::parse(descriptor)?.return_type
            }
            Expr::New {
                class_name,
                descriptor,
                args,
            } => {
                let t = T::object(class_name);
                self.class(j::new, &t)?;
                self.op(j::dup);
                for x in args {
                    self.expr(x)?;
                }
                self.call(InvokeKind::Special, class_name, "<init>", descriptor)?;
                t
            }
            Expr::Monitor { enter, object } => {
                self.expr(object)?;
                self.op(if *enter {
                    j::monitorenter
                } else {
                    j::monitorexit
                });
                T::VOID
            }
            _ => return Err(invalid("unexpected expression in pattern view")),
        })
    }
    fn condition(&mut self, e: &Expr) -> Result<u8> {
        if let Expr::UnOp(UnOp::BoolNot, x) = e {
            self.expr(x)?;
            return Ok(j::ifeq);
        }
        let Expr::BinOp(op, x, y) = e else {
            self.expr(e)?;
            return Ok(j::ifne);
        };
        let test = match op {
            BinOp::Eq => 0,
            BinOp::Ne => 1,
            BinOp::Lt => 2,
            BinOp::Ge => 3,
            BinOp::Gt => 4,
            BinOp::Le => 5,
            _ => return Err(invalid("invalid predicate")),
        };
        let t = self.expr(x)?;
        let base = match y.as_ref() {
            Expr::Null => j::ifnull,
            Expr::Const(c) if c.value == C::Int(0) => j::ifeq,
            _ => {
                let rhs = self.expr(y)?;
                if t.is_reference() || rhs.is_reference() {
                    j::if_acmpeq
                } else {
                    j::if_icmpeq
                }
            }
        };
        Ok(base + test)
    }
}

pub(super) fn schedule(
    ir: &MethodIr,
    pool: &mut Vec<CpEntry>,
    max_locals: u16,
    max_stack: u16,
) -> Result<CodeAttribute> {
    let mut lower = Schedule {
        pool,
        code: vec![],
        labels: HashMap::new(),
        pc: 0,
    };
    for (idx, b) in ir.blocks.iter().enumerate() {
        lower.labels.insert(idx + 1, lower.pc);
        for inst in &b.instructions {
            match inst {
                Inst::Assign { target, value } => {
                    lower.expr(value)?;
                    lower.emit(
                        j::istore + kind(&target.ty),
                        K::LocalVar { index: target.slot },
                    );
                }
                Inst::Effect(e) => {
                    let t = lower.expr(e)?;
                    if !t.is_void() {
                        lower.op(if t.is_wide() { j::pop2 } else { j::pop });
                    }
                }
                Inst::UninitializedAllocation(name) => {
                    lower.class(j::new, &T::object(name))?;
                    lower.op(j::pop);
                }
                Inst::Catch(v) => lower.emit(j::astore, K::LocalVar { index: v.slot }),
            }
        }
        match &b.exit {
            Exit::Goto(to) => {
                if *to as usize != idx + 2 {
                    lower.emit(j::goto, K::Branch { offset: *to as i32 });
                }
            }
            Exit::Return(None) => lower.op(j::r#return),
            Exit::Return(Some(v)) => {
                lower.expr(&v.expr)?;
                lower.op(j::ireturn + kind(&v.ty));
            }
            Exit::Throw(e) => {
                lower.expr(e)?;
                lower.op(j::athrow);
            }
            Exit::Branch {
                condition, taken, ..
            } => {
                let op = lower.condition(condition)?;
                lower.emit(
                    op,
                    K::Branch {
                        offset: *taken as i32,
                    },
                );
            }
            Exit::Switch {
                selector,
                cases,
                default,
            } => {
                lower.expr(selector)?;
                lower.emit(
                    j::lookupswitch,
                    K::LookupSwitch {
                        default_offset: *default as i32,
                        pairs: cases.iter().map(|(key, id)| (*key, *id as i32)).collect(),
                    },
                );
            }
        }
    }
    lower.labels.insert(ir.blocks.len() + 1, lower.pc);
    if ir.handlers.is_empty() {
        super::stackify::stackify(&mut lower.code, &mut lower.labels, lower.pc, lower.pool);
    }
    let label = |pc: usize| {
        lower
            .labels
            .get(&pc)
            .copied()
            .ok_or_else(|| invalid(format!("invalid branch target {pc}")))
    };
    for inst in &mut lower.code {
        let delta = |target: i32| {
            Ok::<i32, crate::DecompileError>(label(target as usize)? as i32 - inst.offset as i32)
        };
        match &mut inst.kind {
            K::Branch { offset } => *offset = delta(*offset)?,
            K::LookupSwitch {
                default_offset,
                pairs,
            } => {
                *default_offset = delta(*default_offset)?;
                for (_, dest) in pairs {
                    *dest = delta(*dest)?;
                }
            }
            _ => {}
        }
    }

    let position = |id: u32| {
        u16::try_from(label(id as usize)?).map_err(|_| invalid("exception offset overflow"))
    };
    let exception_table = ir
        .handlers
        .iter()
        .map(|h| {
            Ok(ExceptionHandler {
                start_pc: position(h.start)?,
                end_pc: position(h.end)?,
                handler_pc: position(h.target)?,
                catch_type: h.catch_type.clone(),
            })
        })
        .collect::<Result<_>>()?;
    let length = label(ir.blocks.len() + 1)?.min(u16::MAX as u32) as u16;
    let locals = ir
        .parameters
        .iter()
        .filter_map(|p| {
            Some(LocalVariable {
                start_pc: 0,
                length,
                index: p.slot,
                name: p.name.clone()?,
                descriptor: p.ty.to_descriptor(),
            })
        })
        .collect::<Vec<_>>();
    let attributes = if locals.is_empty() {
        vec![]
    } else {
        vec![Attribute::LocalVariableTable(locals)]
    };
    Ok(CodeAttribute {
        max_stack,
        max_locals,
        instructions: lower.code.into(),
        exception_table,
        attributes,
    })
}
