//! Direct Dalvik register-to-value lowering. SSA phi components share one
//! mutable local. Only control-flow boundaries retain a DEX address during
//! construction. The returned graph contains no opcodes or byte offsets.
use super::{invalid, kotlin::internal, DexAnalysis, MethodAnalysis};
use crate::classfile::{
    attribute::BootstrapMethod,
    constant_pool::{CpEntry, MemberRef},
};
use crate::ir::{
    BinOp, CastKind, ConstExpr, ConstValue as C, Exit, Expr, FieldDir, Handler, InvokeKind,
    IrBlock, IrInstruction as Inst, LocalVarExpr, MethodIr, NewKind, Terminator, UnOp, Value,
};
use crate::types::{
    descriptor::{parse_field_descriptor, MethodDescriptor},
    java_type::JavaType as T,
};
use crate::Result;
use asc_dalvik::Instruction as Op;
use asc_dex::{class_data::EncodedMethod, Dex};
use droidsaw_dex::types::DexType;
use std::collections::{BTreeMap, HashMap};

fn ty(k: u8) -> T {
    match k {
        LONG => T::LONG,
        FLOAT => T::FLOAT,
        DOUBLE => T::DOUBLE,
        REF => T::object("java/lang/Object"),
        _ => T::INT,
    }
}
fn literal(value: C) -> Expr {
    let ty = match value {
        C::Int(_) => T::INT,
        C::Long(_) => T::LONG,
        C::Float(_) => T::FLOAT,
        C::Double(_) => T::DOUBLE,
        C::ClassRef(_) => T::object("java/lang/Class"),
        C::StringRef(_) => T::object("java/lang/String"),
        C::Null => return Expr::Null,
    };
    Expr::Const(ConstExpr { value, ty })
}
fn int(n: i32) -> Expr {
    literal(C::Int(n))
}
fn binary(op: BinOp, a: Expr, b: Expr) -> Expr {
    Expr::BinOp(op, Box::new(a), Box::new(b))
}
// A DEX const/4 0 may also be a null reference. Resolve this at the
// throw site only, since the same SSA definition can have numeric uses.
fn resolve_null_throws(blocks: &mut [IrBlock]) {
    let mut candidates: HashMap<u16, bool> = blocks
        .iter()
        .filter_map(|b| match &b.exit {
            Exit::Throw(Expr::LocalVar(v)) if v.ty == T::INT => Some((v.slot, false)),
            _ => None,
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    for inst in blocks.iter().flat_map(|b| &b.instructions) {
        match inst {
            Inst::Assign {
                target,
                value:
                    Expr::Const(ConstExpr {
                        value: C::Int(0), ..
                    }),
            } => {
                if let Some(zero) = candidates.get_mut(&target.slot) {
                    *zero = true;
                }
            }
            Inst::Assign { target, .. } | Inst::Catch(target) => {
                candidates.remove(&target.slot);
            }
            _ => {}
        }
    }
    for block in blocks {
        if matches!(&block.exit, Exit::Throw(Expr::LocalVar(v)) if candidates.get(&v.slot)==Some(&true))
        {
            block.exit = Exit::Throw(Expr::Null);
        }
    }
}
fn kind_of(ty: &T) -> u8 {
    kind(&ty.to_descriptor())
}
const INT: u8 = 0;
const LONG: u8 = 1;
const FLOAT: u8 = 2;
const DOUBLE: u8 = 3;
const REF: u8 = 4;
fn kind(s: &str) -> u8 {
    match s.as_bytes().first() {
        Some(b'J') => LONG,
        Some(b'F') => FLOAT,
        Some(b'D') => DOUBLE,
        Some(b'L' | b'[') => REF,
        _ => INT,
    }
}
fn width(k: u8) -> usize {
    if matches!(k, LONG | DOUBLE) {
        2
    } else {
        1
    }
}

struct Lower<'a> {
    dex: Dex<'a>,
    analysis: &'a MethodAnalysis,
    bootstraps: &'a mut Vec<BootstrapMethod>,
    lambdas: &'a HashMap<String, super::desugar::Lambda>,
    array_types: HashMap<(usize, u16), u8>,
    pool: &'a mut Vec<CpEntry>,
    instructions: Vec<Inst>,
    locals: HashMap<u16, LocalVarExpr>,
    // The high registers hold the incoming argument words. A parameter
    // overwritten by D8 receives a fresh slot, so Kotlin parameters stay val.
    first_param: u16,

    arg_words: u16,
    slots: HashMap<(usize, u16), u16>,
    phi_slots: HashMap<(droidsaw_dex::cfg::BlockIdx, u16), u16>,
    types: HashMap<(usize, u16), u8>,
    definitions: HashMap<usize, u8>,
    destinations: HashMap<usize, u16>,
    source: usize,
    pending_new: HashMap<u16, String>,
    aliases: HashMap<u16, u16>,
}

impl Lower<'_> {
    fn index(&mut self, entry: CpEntry) -> Result<u16> {
        let index = u16::try_from(self.pool.len() + 1)
            .map_err(|_| invalid("class has too many constants"))?;
        self.pool.push(entry);
        Ok(index)
    }
    // Each connected component of phi inputs denotes one mutable source
    // variable. Independent definitions sharing a DEX register stay separate.
    fn seed(&mut self, analysis: &MethodAnalysis, mut next: u16) -> Result<u16> {
        use droidsaw_dex::ssa::VarId;
        let mut links: HashMap<&VarId, Vec<&VarId>> = HashMap::new();
        for block in analysis.ssa.blocks.values() {
            for phi in &block.phis {
                for input in phi.operands.values() {
                    links.entry(&phi.dst).or_default().push(input);
                    links.entry(input).or_default().push(&phi.dst);
                }
            }
        }
        let mut slots = HashMap::new();
        for var in analysis.ssa.param_vars.iter().chain(
            analysis
                .ssa
                .blocks
                .values()
                .flat_map(|b| b.insns.iter().filter_map(|i| i.dst.as_ref())),
        ) {
            if slots.contains_key(var) {
                continue;
            }
            let mut slot = if analysis.ssa.param_vars.contains(var) {
                var.reg()
                    .checked_sub(self.first_param)
                    .ok_or_else(|| invalid("bad parameter register"))?
            } else {
                let s = next;
                next = next
                    .checked_add(2)
                    .ok_or_else(|| invalid("too many local definitions"))?;
                s
            };
            if slot < self.arg_words && links.contains_key(var) {
                // A loop can merge an incoming argument and subsequent writes.
                // Initialize a mutable copy on the synthetic entry edge.
                let k = analysis
                    .types
                    .types
                    .get(var)
                    .and_then(type_kind)
                    .unwrap_or(INT);
                let input = self.local(slot, ty(k));
                slot = next;
                next = next
                    .checked_add(2)
                    .ok_or_else(|| invalid("too many merged parameters"))?;
                self.set(slot, ty(k), input);
            }
            let mut work = vec![var];
            while let Some(value) = work.pop() {
                if slots.insert(value, slot).is_none() {
                    if let Some(adjacent) = links.get(value) {
                        work.extend(adjacent);
                    }
                }
            }
        }
        for block in analysis.ssa.blocks.values() {
            for phi in &block.phis {
                if let Some(&slot) = slots.get(&phi.dst) {
                    self.phi_slots.insert((block.id, phi.dst.reg()), slot);
                }
            }
            for item in &block.insns {
                let pc = item.insn.addr as usize * 2;
                for var in &item.uses {
                    if let Some(&slot) = slots.get(var) {
                        self.slots.insert((pc, var.reg()), slot);
                    }
                    if let Some(DexType::ArrayRef(element)) = analysis.types.types.get(var) {
                        let e = match **element {
                            DexType::Int => b'I',
                            DexType::Long => b'J',
                            DexType::Short => b'S',
                            DexType::Char => b'C',
                            DexType::Float => b'F',
                            DexType::Double => b'D',
                            DexType::Boolean => b'Z',
                            DexType::Byte => b'B',
                            _ => b'L',
                        };
                        self.array_types.insert((pc, var.reg()), e);
                    }
                    if let Some(k) = analysis.types.types.get(var).and_then(type_kind) {
                        self.types.insert((pc, var.reg()), k);
                    }
                }
                if let Some(var) = &item.dst {
                    if let Some(&slot) = slots.get(var) {
                        self.destinations.insert(pc, slot);
                    }
                    if let Some(k) = analysis.types.types.get(var).and_then(type_kind) {
                        self.definitions.insert(pc, k);
                    }
                }
            }
        }
        Ok(next)
    }
    fn ty(&self, reg: u16) -> u8 {
        self.types.get(&(self.source, reg)).copied().unwrap_or(INT)
    }
    // The SSA decoder exposes at most five argument words. For 3rc/4rcc
    // instructions recover the other words from the reaching definitions
    // at this point. Stop at a phi or a local write on each predecessor.
    fn range_slot(&self, reg: u16) -> Option<u16> {
        let cfg = &self.analysis.cfg;
        let start = *cfg
            .addr_to_block
            .range(..=u32::try_from(self.source / 2).ok()?)
            .next_back()?
            .1;
        let mut pending = vec![(start, self.source)];
        let mut visited = std::collections::HashSet::new();
        let mut result = None;
        while let Some((id, limit)) = pending.pop() {
            if !visited.insert((id, limit)) {
                continue;
            }
            let ssa = self.analysis.ssa.blocks.get(&id)?;
            let slot = if let Some(insn) = ssa.insns.iter().rev().find(|insn| {
                (insn.insn.addr as usize) * 2 < limit
                    && insn.dst.as_ref().is_some_and(|v| v.reg() == reg)
            }) {
                self.destinations
                    .get(&(insn.insn.addr as usize * 2))
                    .copied()?
            } else if let Some(slot) = self.phi_slots.get(&(id, reg)) {
                *slot
            } else if id == cfg.entry {
                reg.checked_sub(self.first_param)?
            } else {
                pending.extend(
                    cfg.blocks
                        .get(id.0 as usize)?
                        .predecessors
                        .iter()
                        .map(|p| (*p, usize::MAX)),
                );
                continue;
            };
            if result.replace(slot).is_some_and(|other| other != slot) {
                return None;
            }
        }
        result
    }
    fn input_slot(&self, reg: u16) -> u16 {
        self.slots
            .get(&(self.source, reg))
            .copied()
            .unwrap_or(self.arg_words + reg)
    }
    fn read(&self, reg: u16, k: u8) -> Expr {
        self.local(self.input_slot(reg), ty(k))
    }
    fn local(&self, slot: u16, ty: T) -> Expr {
        Expr::LocalVar(self.locals.get(&slot).cloned().unwrap_or(LocalVarExpr {
            slot,
            ty,
            name: None,
        }))
    }
    fn destination(&self, pc: usize, reg: u16) -> u16 {
        self.destinations
            .get(&pc)
            .copied()
            .unwrap_or(self.arg_words + reg)
    }
    fn set(&mut self, slot: u16, ty: T, value: Expr) {
        let target = LocalVarExpr {
            slot,
            ty,
            name: None,
        };
        self.locals.insert(slot, target.clone());
        self.instructions.push(Inst::Assign { target, value });
    }
    fn assign(&mut self, reg: u16, ty: T, value: Expr) {
        self.set(self.destination(self.source, reg), ty, value);
    }
    fn result(&mut self, next: Option<&Op>, ty: T, value: Expr) {
        if let Some(m) = next.filter(|m| matches!(m.opcode.value, 0x0a..=0x0c) && !ty.is_void()) {
            self.set(self.destination(m.pc, m.a as u16), ty, value);
        } else {
            self.instructions.push(Inst::Effect(value));
        }
    }
    fn lambda(
        &mut self,
        target: MemberRef,
        descriptor: &str,
        sam: &str,
        name: &str,
        handle: u8,
        args: Vec<Expr>,
    ) -> Result<Expr> {
        let factory = MemberRef {
            class_name: "java/lang/invoke/LambdaMetafactory".into(),
            name: "metafactory".into(),
            descriptor: concat!(
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;",
                "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodType;",
                "Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)",
                "Ljava/lang/invoke/CallSite;"
            )
            .into(),
        };
        let bootstrap_method_ref = self.index(CpEntry::MethodHandle {
            reference_kind: 6,
            reference: Box::new(CpEntry::Methodref(factory)),
        })?;
        let method_type = self.index(CpEntry::MethodType(sam.into()))?;
        let implementation = self.index(CpEntry::MethodHandle {
            reference_kind: handle,
            reference: Box::new(CpEntry::Methodref(target)),
        })?;
        let bootstrap_attr_index = u16::try_from(self.bootstraps.len())
            .map_err(|_| invalid("too many lambda bootstraps"))?;
        self.bootstraps.push(BootstrapMethod {
            bootstrap_method_ref,
            arguments: vec![method_type, implementation, method_type],
        });
        Ok(Expr::InvokeDynamic {
            bootstrap_index: bootstrap_attr_index,
            name: name.into(),
            descriptor: descriptor.into(),
            args,
            concat_recipe: None,
            lambda_body: None,
        })
    }
    fn custom(&mut self, i: &Op, next: Option<&Op>) -> Result<()> {
        use asc_dex::{encoded::EncodedValue as V, MethodHandleKind as H};
        let call = self.dex.call_site(i.b as u32)?;
        let factory = self.dex.method_handle(call.bootstrap)?;
        let signature = self
            .dex
            .method_signature(factory.field_or_method_idx.into())?;
        let [V::MethodType(sam), V::MethodHandle(implementation), V::MethodType(_), ..] =
            call.extra_args.as_slice()
        else {
            return Err(invalid("non-lambda invoke-custom"));
        };
        if !signature.starts_with("Ljava/lang/invoke/LambdaMetafactory;->metafactory(") {
            return Err(invalid("unsupported invoke-custom bootstrap"));
        }
        let handle = self.dex.method_handle(*implementation)?;
        let kind_id = match handle.kind {
            H::InvokeStatic => 6,
            H::InvokeInstance => 5,
            H::InvokeInterface => 9,
            H::InvokeConstructor => 8,
            H::InvokeDirect => 7,
            _ => return Err(invalid("invalid SAM method handle")),
        };
        let method = self.dex.method_id(handle.field_or_method_idx.into())?;
        let target = MemberRef {
            class_name: internal(&self.dex.type_descriptor(method.class_idx.into())?).into(),
            name: self.dex.string(method.name_idx)?.into(),
            descriptor: self.dex.proto_descriptor(method.proto_idx.into())?.into(),
        };
        let mut args = Vec::new();
        let mut pos = 0;
        for id in self.dex.proto_params(call.method_type)? {
            let k = kind(&self.dex.type_descriptor(id.into())?);
            args.push(self.read(
                *i.regs.get(pos).ok_or_else(|| invalid("missing capture"))?,
                k,
            ));
            pos += width(k);
        }
        if pos != i.regs.len() {
            return Err(invalid("invalid capture list"));
        }
        let value = self.lambda(
            target,
            &self.dex.proto_descriptor(call.method_type)?,
            &self.dex.proto_descriptor(*sam)?,
            &self.dex.string(call.method_name)?,
            kind_id,
            args,
        )?;
        self.result(
            next,
            MethodDescriptor::parse(&self.dex.proto_descriptor(call.method_type)?)?.return_type,
            value,
        );
        Ok(())
    }
    fn invoke(&mut self, i: &Op, next: Option<&Op>) -> Result<()> {
        let method = self.dex.method_id(i.b as u32)?;
        let owner = internal(&self.dex.type_descriptor(method.class_idx.into())?).to_string();
        let name = self.dex.string(method.name_idx)?;
        let descriptor = self.dex.proto_descriptor(method.proto_idx.into())?;
        let md = MethodDescriptor::parse(&descriptor)?;
        let kind = match i.opcode.value {
            0x71 | 0x77 => InvokeKind::Static,
            0x6f | 0x70 | 0x75 | 0x76 => InvokeKind::Special,
            0x72 | 0x78 => InvokeKind::Interface,
            _ => InvokeKind::Virtual,
        };
        let receiver = if kind == InvokeKind::Static {
            None
        } else {
            Some(
                *i.regs
                    .first()
                    .ok_or_else(|| invalid("missing invoke receiver"))?,
            )
        };
        let mut pos = usize::from(receiver.is_some());
        let mut args = vec![];
        for param in md.params {
            let reg = *i
                .regs
                .get(pos)
                .ok_or_else(|| invalid("missing invoke argument"))?;
            args.push(self.read(reg, kind_of(&param)));
            pos += param.stack_size() as usize;
        }
        if pos != i.regs.len() {
            return Err(invalid("invalid argument word count"));
        }
        if let Some(reg) = receiver.filter(|_| name == "<init>") {
            let receiver_slot = self.input_slot(reg);
            let slot = self
                .aliases
                .get(&receiver_slot)
                .copied()
                .unwrap_or(receiver_slot);
            if let Some(class_name) = self.pending_new.remove(&slot) {
                if class_name != owner {
                    return Err(invalid("constructor does not match new-instance"));
                }
                let (ty, expr) = if let Some(lambda) = self.lambdas.get(&owner) {
                    let descriptor = format!("(){}", lambda.interface);
                    (
                        parse_field_descriptor(&lambda.interface)?.0,
                        self.lambda(
                            lambda.target.clone(),
                            &descriptor,
                            "()Ljava/lang/Object;",
                            "invoke",
                            6,
                            vec![],
                        )?,
                    )
                } else {
                    (
                        T::object(&class_name),
                        Expr::New {
                            class_name,
                            args,
                            descriptor,
                        },
                    )
                };
                self.set(slot, ty.clone(), expr);
                let mut bound = Vec::new();
                self.aliases.retain(|&alias, origin| {
                    if *origin != slot {
                        return true;
                    }
                    if alias != slot {
                        bound.push(alias);
                    }
                    false
                });
                bound.sort_unstable();
                for alias in bound {
                    self.set(alias, ty.clone(), self.local(slot, ty.clone()));
                }
                return Ok(());
            }
        }
        let object = receiver.map(|r| Box::new(self.read(r, REF)));
        self.result(
            next,
            md.return_type,
            Expr::Invoke {
                kind,
                owner,
                name,
                descriptor,
                object,
                args,
            },
        );
        Ok(())
    }
    fn field(&mut self, i: &Op) -> Result<()> {
        let op = i.opcode.value;
        let static_ = op >= 0x60;
        let put = matches!(op,0x59..=0x5f|0x67..=0x6d);
        let field = self.dex.field_id(if static_ { i.b } else { i.c } as u32)?;
        let owner = internal(&self.dex.type_descriptor(field.class_idx.into())?).to_string();
        let descriptor = self.dex.type_descriptor(field.type_idx.into())?;
        let expr = Expr::Field {
            owner,
            name: self.dex.string(field.name_idx)?,
            object: (!static_).then(|| Box::new(self.read(i.b as u16, REF))),
            value: put.then(|| Box::new(self.read(i.a as u16, kind(&descriptor)))),
            dir: if put { FieldDir::Put } else { FieldDir::Get },
            descriptor: descriptor.clone(),
        };
        if put {
            self.instructions.push(Inst::Effect(expr));
        } else {
            self.assign(i.a as u16, parse_field_descriptor(&descriptor)?.0, expr);
        }
        Ok(())
    }
    fn switch(&self, pc: usize, expected: usize, selector: Expr) -> Result<Exit> {
        let (_, id) = self
            .analysis
            .cfg
            .addr_to_block
            .range(..=(pc as u32 / 2))
            .next_back()
            .ok_or_else(|| invalid("missing switch block"))?;
        let Some(Terminator::Switch { cases, default }) = self.analysis.terminator(id.0) else {
            return Err(invalid("malformed switch terminator"));
        };
        if cases.len() != expected {
            return Err(invalid("switch target outside code"));
        }
        let address = |id: u32| {
            self.analysis
                .cfg
                .blocks
                .get(id as usize)
                .and_then(|b| b.start_addr.checked_mul(2))
                .ok_or_else(|| invalid("invalid switch target"))
        };
        Ok(Exit::Switch {
            selector,
            cases: cases
                .into_iter()
                .map(|(key, id)| Ok((key, address(id)?)))
                .collect::<Result<_>>()?,
            default: address(default)?,
        })
    }
    fn instruction(
        &mut self,
        i: &Op,
        next: Option<&Op>,
        ret: &T,
        bytes: &[u8],
    ) -> Result<Option<Exit>> {
        let (op, a, b, c) = (i.opcode.value, i.a as u16, i.b as u16, i.c as u16);
        for &reg in i.regs.iter().skip(5) {
            if let Some(slot) = self.range_slot(reg) {
                self.slots.insert((self.source, reg), slot);
            }
        }
        let defined = |k| self.definitions.get(&i.pc).copied().unwrap_or(k);
        match op {
            0x00 | 0x0a..=0x0c => {} // move-result is bound by its producer
            1..=9 => {
                // D8 moves an uninitialized reference into a contiguous range
                // before invoke-direct/range. Defer aliases until construction.
                if op >= 7 {
                    let source = self.input_slot(b);
                    let allocation = self.aliases.get(&source).copied().unwrap_or(source);
                    if self.pending_new.contains_key(&allocation) {
                        self.aliases.insert(self.destination(i.pc, a), allocation);
                        return Ok(None);
                    }
                }
                let k = defined(if op >= 7 {
                    REF
                } else if op >= 4 {
                    LONG
                } else {
                    INT
                });
                let expr = self.read(b, k);
                let t = if let Expr::LocalVar(v) = &expr {
                    v.ty.clone()
                } else {
                    ty(k)
                };
                self.assign(a, t, expr);
            }
            0x0d => {
                let slot = self.destination(i.pc, a);
                let target = LocalVarExpr {
                    slot,
                    ty: T::object("java/lang/Throwable"),
                    name: None,
                };
                self.locals.insert(slot, target.clone());
                self.instructions.push(Inst::Catch(target));
            }
            0x0e => return Ok(Some(Exit::Return(None))),
            0x0f..=0x11 => {
                return Ok(Some(Exit::Return(Some(Value {
                    expr: self.read(a, kind_of(ret)),
                    ty: ret.clone(),
                }))))
            }
            0x12..=0x19 => {
                let n = match op {
                    0x15 => ((i.b as i32) << 16) as i64,
                    0x19 => i.b << 48,
                    _ => i.b,
                };
                let k = defined(if op >= 0x16 { LONG } else { INT });
                let value = match k {
                    REF if n == 0 => C::Null,
                    LONG => C::Long(n),
                    FLOAT => C::Float(f32::from_bits(n as u32)),
                    DOUBLE => C::Double(f64::from_bits(n as u64)),
                    _ => C::Int(n as i32),
                };
                self.assign(a, ty(k), literal(value));
            }
            0x1a | 0x1b => self.assign(
                a,
                T::object("java/lang/String"),
                literal(C::StringRef(self.dex.string(i.b as u32)?.into())),
            ),
            0x1c => self.assign(
                a,
                T::object("java/lang/Class"),
                literal(C::ClassRef(
                    internal(&self.dex.type_descriptor(i.b as u32)?).into(),
                )),
            ),
            0x1d | 0x1e => self.instructions.push(Inst::Effect(Expr::Monitor {
                enter: op == 0x1d,
                object: Box::new(self.read(a, REF)),
            })),
            0x1f => {
                let t = parse_field_descriptor(&self.dex.type_descriptor(b.into())?)?.0;
                self.assign(
                    a,
                    t.clone(),
                    Expr::Cast(CastKind::CheckCast, t, Box::new(self.read(a, REF))),
                );
            }
            0x20 => self.assign(
                a,
                T::BOOLEAN,
                Expr::InstanceOf(
                    Box::new(self.read(b, REF)),
                    parse_field_descriptor(&self.dex.type_descriptor(c.into())?)?.0,
                ),
            ),
            0x21 => self.assign(a, T::INT, Expr::ArrayLength(Box::new(self.read(b, REF)))),
            0x22 => {
                let slot = self.destination(i.pc, a);
                self.pending_new.insert(
                    slot,
                    internal(&self.dex.type_descriptor(b.into())?).to_owned(),
                );
            }
            0x23..=0x25 => {
                let array = self
                    .dex
                    .type_descriptor(if op == 0x23 { c } else { b }.into())?;
                let elem = array
                    .strip_prefix('[')
                    .ok_or_else(|| invalid("expected array descriptor"))?;
                let type_ = parse_field_descriptor(elem)?.0;
                let k = kind(elem);
                let kind =
                    "ZCFDBSIJ"
                        .find(elem)
                        .map_or(NewKind::RefArray, |n| NewKind::PrimitiveArray {
                            atype: 4 + n as u8,
                        });
                let (len, initializer) = if op == 0x23 {
                    (self.read(b, INT), None)
                } else {
                    if width(k) == 2 {
                        return Err(invalid("wide filled-new-array element"));
                    }
                    (
                        int(i.regs.len() as i32),
                        Some(i.regs.iter().map(|r| self.read(*r, k)).collect()),
                    )
                };
                let t = type_.clone().array_of();
                let e = Expr::NewArray {
                    kind,
                    type_,
                    dimensions: vec![len],
                    initializer,
                };
                if op == 0x23 {
                    self.assign(a, t, e);
                } else {
                    self.result(next, t, e);
                }
            }
            0x26 => {
                let p = target(i)?;
                let width = usize::from(asc_dalvik::decode::fetch16(bytes, p, 1));
                let count = usize::from(asc_dalvik::decode::fetch16(bytes, p, 2))
                    | (usize::from(asc_dalvik::decode::fetch16(bytes, p, 3)) << 16);
                if !matches!(width, 1 | 2 | 4 | 8) || count > u16::MAX as usize {
                    return Err(invalid("invalid or oversized array payload"));
                }
                let data = bytes
                    .get(p + 8..p + 8 + count * width)
                    .ok_or_else(|| invalid("truncated array payload"))?;
                let element = self
                    .array_types
                    .get(&(i.pc, a))
                    .copied()
                    .ok_or_else(|| invalid("unknown fill-array-data type"))?;
                for (idx, raw) in data.chunks_exact(width).enumerate() {
                    let mut buf = [0; 8];
                    buf[..width].copy_from_slice(raw);
                    let n = u64::from_le_bytes(buf);
                    let value = match (element, width) {
                        (b'B' | b'Z', 1) => C::Int(n as i8 as i32),
                        (b'C', 2) => C::Int(n as i32),
                        (b'S', 2) => C::Int(n as i16 as i32),
                        (b'I', 4) => C::Int(n as i32),
                        (b'F', 4) => C::Float(f32::from_bits(n as u32)),
                        (b'J', 8) => C::Long(n as i64),
                        (b'D', 8) => C::Double(f64::from_bits(n)),
                        _ => return Err(invalid("payload width does not match array type")),
                    };
                    self.instructions.push(Inst::Effect(Expr::ArrayStore {
                        array: Box::new(self.read(a, REF)),
                        index: Box::new(int(idx as i32)),
                        value: Box::new(literal(value)),
                    }));
                }
            }

            0x27 => return Ok(Some(Exit::Throw(self.read(a, REF)))),
            0x28..=0x2a => return Ok(Some(Exit::Goto(target(i)? as u32))),
            0x2b | 0x2c => {
                let size = usize::from(asc_dalvik::decode::fetch16(bytes, target(i)?, 1));
                return self.switch(i.pc, size, self.read(a, INT)).map(Some);
            }
            0x2d..=0x31 => {
                let k = match op {
                    0x2d | 0x2e => FLOAT,
                    0x31 => LONG,
                    _ => DOUBLE,
                };
                let operator = [
                    BinOp::FCmpL,
                    BinOp::FCmpG,
                    BinOp::DCmpL,
                    BinOp::DCmpG,
                    BinOp::LCmp,
                ][(op - 0x2d) as usize];
                self.assign(
                    a,
                    T::INT,
                    binary(operator, self.read(b, k), self.read(c, k)),
                );
            }
            0x32..=0x3d => {
                let two = op < 0x38;
                let test = (op - 0x32) % 6;
                let reference = test < 2 && (self.ty(a) == REF || (two && self.ty(b) == REF));
                let k = if reference { REF } else { INT };
                let left = self.read(a, k);
                let condition =
                    if !two && test < 2 && matches!(&left,Expr::LocalVar(v) if v.ty==T::BOOLEAN) {
                        if test == 0 {
                            Expr::UnOp(UnOp::BoolNot, Box::new(left))
                        } else {
                            left
                        }
                    } else {
                        let right = if two {
                            self.read(b, k)
                        } else if reference {
                            Expr::Null
                        } else {
                            int(0)
                        };
                        binary(
                            [
                                BinOp::Eq,
                                BinOp::Ne,
                                BinOp::Lt,
                                BinOp::Ge,
                                BinOp::Gt,
                                BinOp::Le,
                            ][test as usize],
                            left,
                            right,
                        )
                    };
                return Ok(Some(Exit::Branch {
                    taken: target(i)? as u32,
                    fallthrough: (i.pc + i.byte_len()) as u32,
                    condition,
                }));
            }
            0x44..=0x51 => {
                let set = op >= 0x4b;
                let elem_type = match (op - 0x44) % 7 {
                    0 | 1 if set => ty(self.ty(a)),
                    0 => ty(defined(INT)),
                    1 => ty(defined(LONG)),
                    2 => ty(REF),
                    3 => T::BOOLEAN,
                    4 => T::BYTE,
                    5 => T::CHAR,
                    _ => T::SHORT,
                };
                let array = Box::new(self.read(b, REF));
                let index = Box::new(self.read(c, INT));
                if set {
                    self.instructions.push(Inst::Effect(Expr::ArrayStore {
                        array,
                        index,
                        value: Box::new(self.read(a, kind_of(&elem_type))),
                    }));
                } else {
                    self.assign(
                        a,
                        elem_type.clone(),
                        Expr::ArrayLoad {
                            array,
                            index,
                            elem_type,
                        },
                    );
                }
            }
            0x52..=0x6d => self.field(i)?,
            0xfc | 0xfd => self.custom(i, next)?,
            0x6e..=0x72 | 0x74..=0x78 => self.invoke(i, next)?,
            0x7b..=0x80 => {
                let k = match op {
                    0x7b | 0x7c => INT,
                    0x7d | 0x7e => LONG,
                    0x7f => FLOAT,
                    _ => DOUBLE,
                };
                let un = if matches!(op, 0x7c | 0x7e) {
                    UnOp::BitNot
                } else {
                    UnOp::Neg
                };
                self.assign(a, ty(k), Expr::UnOp(un, Box::new(self.read(b, k))));
            }
            0x81..=0x8f => {
                use CastKind::*;
                let idx = (op - 0x81) as usize;
                let (cast, t) = [
                    (I2L, T::LONG),
                    (I2F, T::FLOAT),
                    (I2D, T::DOUBLE),
                    (L2I, T::INT),
                    (L2F, T::FLOAT),
                    (L2D, T::DOUBLE),
                    (F2I, T::INT),
                    (F2L, T::LONG),
                    (F2D, T::DOUBLE),
                    (D2I, T::INT),
                    (D2L, T::LONG),
                    (D2F, T::FLOAT),
                    (I2B, T::BYTE),
                    (I2C, T::CHAR),
                    (I2S, T::SHORT),
                ][idx]
                    .clone();
                self.assign(
                    a,
                    t.clone(),
                    Expr::Cast(cast, t, Box::new(self.read(b, (idx / 3) as u8 % 4))),
                );
            }
            0x90..=0xe2 => {
                let (k, idx, x, y) = if op < 0xd0 {
                    let n = (op - 0x90) % 32;
                    let (k, idx) = match n {
                        0..=10 => (INT, n),
                        11..=21 => (LONG, n - 11),
                        22..=26 => (FLOAT, n - 22),
                        _ => (DOUBLE, n - 27),
                    };
                    let (x, y) = if op < 0xb0 { (b, c) } else { (a, b) };
                    (k, idx, x, y)
                } else {
                    (INT, if op < 0xd8 { op - 0xd0 } else { op - 0xd8 }, b, 0)
                };

                let mut lhs = self.read(x, k);
                let mut rhs = if op < 0xd0 {
                    self.read(y, if idx >= 8 { INT } else { k })
                } else {
                    int(i.c as i32)
                };
                if matches!(op, 0xd1 | 0xd9) {
                    std::mem::swap(&mut lhs, &mut rhs);
                }
                let operator = [
                    BinOp::Add,
                    BinOp::Sub,
                    BinOp::Mul,
                    BinOp::Div,
                    BinOp::Rem,
                    BinOp::And,
                    BinOp::Or,
                    BinOp::Xor,
                    BinOp::Shl,
                    BinOp::Shr,
                    BinOp::Ushr,
                ][idx as usize];
                self.assign(a, ty(k), binary(operator, lhs, rhs));
            }
            _ => return Err(invalid(format!("unsupported Dalvik opcode {op:#04x}"))),
        }
        Ok(None)
    }
}
/// D8 can fold `null instanceof Object` to false while keeping Kotlin's
/// reified IS marker. Only restore a folded test in a synthetic, nullary
/// boolean stub whose entire straight-line body has no other candidate value.
fn folded_type_test(
    dex: &Dex<'_>,
    ops: &[Op],
    m: &EncodedMethod,
    desc: &str,
) -> Result<Option<usize>> {
    if m.access_flags & 0x1008 != 0x1008 || desc != "()Z" || ops.len() < 5 {
        return Ok(None);
    }
    let (prefix, tail) = ops.split_at(ops.len() - 5);
    let [kind, parameter, marker, zero, ret] = tail else {
        return Ok(None);
    };
    if !prefix
        .iter()
        .all(|i| matches!(i.opcode.value, 0 | 0x12..=0x14) && i.b == 0)
        || !matches!(kind.opcode.value, 0x12..=0x14)
        || kind.b != 3
        || !matches!(parameter.opcode.value, 0x1a | 0x1b)
        || !matches!(marker.opcode.value, 0x71 | 0x77)
        || marker.regs != [kind.a as u16, parameter.a as u16]
        || !matches!(zero.opcode.value, 0x12..=0x14)
        || zero.b != 0
        || ret.opcode.value != 0x0f
        || ret.a != zero.a
    {
        return Ok(None);
    }
    Ok((dex.method_signature(marker.b as u32)?
        == "Lkotlin/jvm/internal/Intrinsics;->reifiedOperationMarker(ILjava/lang/String;)V")
        .then_some(zero.pc))
}
/// A check-cast to Iterable after an ordinary List factory erases the element
/// type inferred from the factory arguments. D8 inserts it for debug scopes.
fn redundant_list_cast(dex: &Dex<'_>, ops: &[Op], i: usize) -> Result<bool> {
    if i < 2
        || ops[i].opcode.value != 0x1f
        || ops[i - 1].opcode.value != 0x0c
        || ops[i - 1].a != ops[i].a
        || !matches!(ops[i - 2].opcode.value, 0x71 | 0x77)
    {
        return Ok(false);
    }
    let producer = dex.method_signature(ops[i - 2].b as u32)?;
    Ok(
        dex.type_descriptor(ops[i].b as u32)? == "Ljava/lang/Iterable;"
            && producer.starts_with("Lkotlin/collections/")
            && (producer.ends_with(")Ljava/util/List;")
                || producer.ends_with(")Ljava/util/ArrayList;")),
    )
}
fn target(i: &Op) -> Result<usize> {
    i.target()
        .ok_or_else(|| invalid("negative DEX branch target"))
}
fn type_kind(ty: &DexType) -> Option<u8> {
    Some(match ty {
        DexType::Null | DexType::Ref(_) | DexType::ArrayRef(_) => REF,
        DexType::Long => LONG,
        DexType::Double => DOUBLE,
        DexType::Float => FLOAT,
        DexType::Bottom | DexType::Top => return None,
        _ => INT,
    })
}

/// D8 emits a comparison with the suspension sentinel followed by two returns.
/// For a terminal suspend call returning Unit, keep the call and the Unit return.
fn suspend_tail(
    dex: &Dex<'_>,
    ops: &[Op],
    descriptor: &str,
) -> Result<Option<std::ops::Range<usize>>> {
    if !descriptor.ends_with("Lkotlin/coroutines/Continuation;)Ljava/lang/Object;") {
        return Ok(None);
    }
    let Some([call, result, marker, sentinel, test, ret, rest @ ..]) = ops
        .iter()
        .position(|op| op.opcode.value == 0x33 && op.target().is_some())
        .and_then(|i| i.checked_sub(4))
        .and_then(|i| ops.get(i..))
    else {
        return Ok(None);
    };
    if !matches!(call.opcode.value, 0x6e..=0x72 | 0x74..=0x78)
        || result.opcode.value != 0x0c
        || !matches!(marker.opcode.value, 0x71 | 0x77)
        || sentinel.opcode.value != 0x0c
        || test.a != result.a
        || test.b != sentinel.a
        || ret.opcode.value != 0x11
        || ret.a != result.a
    {
        return Ok(None);
    }
    let Some(unit) = rest.iter().find(|i| i.opcode.value != 0) else {
        return Ok(None);
    };
    let Some(destination) = test.target() else {
        return Ok(None);
    };
    if unit.opcode.value != 0x62
        || destination < ret.pc+ret.byte_len() || destination > unit.pc
        || !dex.method_signature(call.b as u32)?.ends_with("Lkotlin/coroutines/Continuation;)Ljava/lang/Object;")
        || dex.method_signature(marker.b as u32)? != "Lkotlin/coroutines/intrinsics/IntrinsicsKt;->getCOROUTINE_SUSPENDED()Ljava/lang/Object;"
        || dex.field_signature(unit.b as u32)? != "Lkotlin/Unit;->INSTANCE:Lkotlin/Unit;"
        || !rest.iter().filter(|i|i.opcode.value!=0).nth(1).is_some_and(|i|i.opcode.value==0x11 && i.a==unit.a) {
        return Ok(None);
    }
    let range = result.pc..unit.pc;
    if ops
        .iter()
        .any(|i| i.pc != test.pc && i.target().is_some_and(|t| range.contains(&t)))
    {
        return Ok(None);
    }
    Ok(Some(range))
}
pub(super) fn method(
    analysis: &DexAnalysis<'_>,
    m: &EncodedMethod,
    descriptor: &str,
    pool: &mut Vec<CpEntry>,
    bootstraps: &mut Vec<BootstrapMethod>,
) -> Result<(MethodIr, u16, u16)> {
    let raw = analysis.file.code(m.code_off)?;
    let ops = super::instructions(&raw)?;
    let m_analysis = analysis.method(m)?;
    let max_locals = raw
        .registers_size
        .checked_add(raw.ins_size)
        .ok_or_else(|| invalid("local slot overflow"))?;
    let mut lower = Lower {
        dex: analysis.file.view(),
        analysis: &m_analysis,
        bootstraps,
        lambdas: &analysis.lambdas,
        array_types: HashMap::new(),
        pool,
        instructions: vec![],
        locals: HashMap::new(),
        first_param: raw
            .registers_size
            .checked_sub(raw.ins_size)
            .ok_or_else(|| invalid("invalid input register count"))?,

        arg_words: raw.ins_size,
        slots: HashMap::new(),
        phi_slots: HashMap::new(),
        types: HashMap::new(),
        definitions: HashMap::new(),
        destinations: HashMap::new(),
        source: 0,
        pending_new: HashMap::new(),
        aliases: HashMap::new(),
    };
    let md = MethodDescriptor::parse(descriptor)?;
    let mut slot = u16::from(m.access_flags & 8 == 0);
    if slot != 0 {
        let id = lower.dex.method_id(m.method_idx)?;
        let owner = lower.dex.type_descriptor(id.class_idx.into())?;
        lower.locals.insert(
            0,
            LocalVarExpr {
                slot: 0,
                ty: T::object(internal(&owner)),
                name: Some("this".into()),
            },
        );
    }
    let debug = analysis.file.debug_info(&raw)?;
    let mut parameters = vec![];
    for (n, ty) in md.params.into_iter().enumerate() {
        let name = debug
            .as_ref()
            .and_then(|d| d.parameter_names.get(n))
            .copied()
            .flatten()
            .map(|id| lower.dex.string(id))
            .transpose()?;
        let param = LocalVarExpr {
            slot,
            ty: ty.clone(),
            name,
        };
        lower.locals.insert(slot, param.clone());
        parameters.push(param);
        slot = slot
            .checked_add(ty.stack_size() as u16)
            .ok_or_else(|| invalid("parameter overflow"))?;
    }
    if slot != raw.ins_size {
        return Err(invalid("wrong argument width"));
    }
    let max_locals = lower.seed(&m_analysis, max_locals)?;
    let type_test = folded_type_test(&lower.dex, &ops, m, descriptor)?;
    let tail = if raw.tries.is_empty() {
        suspend_tail(&lower.dex, &ops, descriptor)?
    } else {
        None
    };
    let mut handlers = vec![];
    let mut leaders = BTreeMap::from([(0, 0)]);
    for t in &raw.tries {
        let handler = raw
            .handler_for(t)
            .ok_or_else(|| invalid("missing handler"))?;
        let start = t
            .start_addr
            .checked_mul(2)
            .ok_or_else(|| invalid("protected range overflow"))?;
        let end = start
            .checked_add(u32::from(t.insn_count) * 2)
            .ok_or_else(|| invalid("protected range overflow"))?;
        leaders.insert(start, 0);
        leaders.insert(end, 0);
        for (id, addr) in handler
            .catches
            .iter()
            .map(|(id, a)| (Some(*id), *a))
            .chain(handler.catch_all_addr.map(|a| (None, a)))
        {
            let target = addr
                .checked_mul(2)
                .ok_or_else(|| invalid("handler overflow"))?;
            leaders.insert(target, 0);
            let catch_type = id
                .map(|id| {
                    lower
                        .dex
                        .type_descriptor(id)
                        .map(|s| internal(&s).to_string())
                })
                .transpose()?;
            handlers.push(Handler {
                start,
                end,
                target,
                catch_type,
            });
        }
    }
    // Labels are resolved after processing every payload and folded idiom.
    let mut used = std::collections::HashSet::new();
    let mut allocations = Vec::new();
    for block in m_analysis.ssa.blocks.values() {
        for phi in &block.phis {
            used.extend(phi.operands.values());
        }
        for item in &block.insns {
            used.extend(&item.uses);
            if item.insn.op == droidsaw_dex::opcodes::Opcode::NewInstance {
                if let Some(var) = &item.dst {
                    allocations.push((item.insn.addr as usize * 2, var));
                }
            }
        }
    }
    let dead = allocations
        .into_iter()
        .filter_map(|(pc, var)| (!used.contains(var)).then_some(pc))
        .collect::<std::collections::HashSet<_>>();
    let mut rows = vec![];
    let mut last_exit = false;
    for (idx, i) in ops.iter().enumerate() {
        if i.payload.is_some() || tail.as_ref().is_some_and(|r| r.contains(&i.pc)) {
            continue;
        }
        lower.source = i.pc;
        let pc = u32::try_from(i.pc).map_err(|_| invalid("method too large"))?;
        if last_exit {
            leaders.insert(pc, 0);
        }
        let exit = if i.opcode.value == 0x22
            && ops
                .get(idx + 1)
                .is_some_and(|n| n.opcode.value == 0x27 && n.a != i.a)
            && handlers
                .iter()
                .any(|h| h.start == pc && h.end == pc + i.byte_len() as u32)
        {
            // If the only normal successor throws a different register,
            // the uninitialized reference never escapes. The exceptional
            // edge sees the destination's value *before* the allocation.
            let reg = i.a as u16;
            let destination = lower.destination(i.pc, reg);
            if let Some(previous) = lower
                .range_slot(reg)
                .and_then(|s| lower.locals.get(&s))
                .cloned()
            {
                lower.locals.insert(destination, previous);
            }
            let name = lower.dex.type_descriptor(i.b as u32)?;
            lower
                .instructions
                .push(Inst::UninitializedAllocation(internal(&name).to_owned()));
            None
        } else if dead.contains(&i.pc) {
            // Enum.valueOf sometimes replaces construction but leaves an
            // allocation whose SSA value has no reads or phi uses.
            None
        } else if type_test == Some(i.pc) {
            lower.assign(
                i.a as u16,
                T::BOOLEAN,
                Expr::InstanceOf(Box::new(Expr::Null), ty(REF)),
            );
            None
        } else if redundant_list_cast(&lower.dex, &ops, idx)? {
            lower.assign(i.a as u16, ty(REF), lower.read(i.a as u16, REF));
            None
        } else {
            let next = ops
                .get(idx + 1)
                .filter(|n| !tail.as_ref().is_some_and(|r| r.contains(&n.pc)));
            lower.instruction(i, next, &md.return_type, raw.insns)?
        };
        if let Some(flow) = &exit {
            for dest in flow.successors() {
                leaders.insert(dest, 0);
            }
        }
        last_exit = exit.is_some();
        rows.push((pc, std::mem::take(&mut lower.instructions), exit));
    }
    if !lower.pending_new.is_empty() {
        return Err(invalid("unpaired new-instance"));
    }
    let mut blocks = vec![];
    let mut instructions = vec![];
    // Even an empty lowered block can delimit a protected range (for
    // example new-instance before a constructor in the next block).
    let mut open_block = false;
    for (pc, ops, exit) in rows {
        if let Some(id) = leaders.get_mut(&pc) {
            if open_block {
                blocks.push(IrBlock {
                    instructions: std::mem::take(&mut instructions),
                    exit: Exit::Goto(pc),
                });
            }
            *id = blocks.len() as u32 + 1;
        }
        instructions.extend(ops);
        open_block = exit.is_none();
        if let Some(exit) = exit {
            blocks.push(IrBlock {
                instructions: std::mem::take(&mut instructions),
                exit,
            });
        }
    }
    if blocks.is_empty() || !instructions.is_empty() {
        return Err(invalid("method falls off end"));
    }
    let end_id = blocks.len() as u32 + 1;
    let resolve = |pc: &mut u32| -> Result<()> {
        *pc = leaders
            .get(pc)
            .copied()
            .filter(|id| *id > 0 && *id < end_id)
            .ok_or_else(|| invalid(format!("invalid control-flow target {pc}")))?;
        Ok(())
    };
    for b in &mut blocks {
        match &mut b.exit {
            Exit::Goto(x) => resolve(x)?,
            Exit::Branch {
                taken, fallthrough, ..
            } => {
                resolve(taken)?;
                resolve(fallthrough)?;
            }
            Exit::Switch { cases, default, .. } => {
                resolve(default)?;
                for (_, id) in cases {
                    resolve(id)?;
                }
            }
            _ => {}
        }
    }
    for h in &mut handlers {
        resolve(&mut h.start)?;
        resolve(&mut h.target)?;
        if h.end as usize == raw.insns.len() {
            h.end = end_id;
        } else {
            resolve(&mut h.end)?;
        }
    }
    resolve_null_throws(&mut blocks);
    Ok((
        MethodIr {
            parameters,
            blocks,
            handlers,
        },
        max_locals,
        raw.outs_size.saturating_add(4),
    ))
}
