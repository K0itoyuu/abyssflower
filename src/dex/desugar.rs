//! D8's zero-capture SAM wrapper and the optional R8 static forwarding bridge.
//! Only consume a wrapper if its constructor and invocation have no other effects.
use super::{instructions, kotlin::internal, DexFile};
use crate::{classfile::constant_pool::MemberRef, Result};
use std::collections::HashMap;

pub(super) struct Lambda {
    pub owner: String,
    pub interface: String,
    pub target: MemberRef,
}

fn static_forward(file: &DexFile, off: u32) -> Result<Option<u32>> {
    let code = file.code(off)?;
    if !code.tries.is_empty() || code.insns.len() > 10 {
        return Ok(None);
    }
    let ops = instructions(&code)?;
    let [call, moved, ret] = ops.as_slice() else {
        return Ok(None);
    };
    Ok((matches!(call.opcode.value, 0x71 | 0x77)
        && call.regs.is_empty()
        && moved.opcode.value == 0x0c
        && ret.opcode.value == 0x11
        && moved.a == ret.a)
        .then_some(call.b as u32))
}

pub(super) fn discover(file: &DexFile) -> Result<HashMap<String, Lambda>> {
    let dex = file.view();
    let mut map = HashMap::new();
    let mut bridges = HashMap::new();
    for c in file.classes() {
        if !c.name().contains("$$ExternalSyntheticLambda")
            || c.definition.access_flags & 0x1000 == 0
        {
            continue;
        }
        let data = file.members(c.index)?;
        let ([ctor], [invoke]) = (
            data.direct_methods.as_slice(),
            data.virtual_methods.as_slice(),
        ) else {
            continue;
        };
        if data.fields().next().is_some()
            || !dex
                .method_signature(ctor.method_idx)?
                .ends_with("-><init>()V")
            || !dex
                .method_signature(invoke.method_idx)?
                .ends_with("->invoke()Ljava/lang/Object;")
        {
            continue;
        }
        let interfaces = dex.type_list(c.definition.interfaces_off)?;
        let [interface] = interfaces.as_slice() else {
            continue;
        };
        let interface = dex.type_descriptor((*interface).into())?;
        if interface != "Lkotlin/jvm/functions/Function0;" {
            continue;
        }
        let init = file.code(ctor.code_off)?;
        let init_ops = instructions(&init)?;
        let [super_call, ret] = init_ops.as_slice() else {
            continue;
        };
        if super_call.opcode.value != 0x70
            || !init.tries.is_empty()
            || ret.opcode.value != 0x0e
            || dex.method_signature(super_call.b as u32)? != "Ljava/lang/Object;-><init>()V"
        {
            continue;
        }
        let Some(mut target) = static_forward(file, invoke.code_off)? else {
            continue;
        };
        let mut method = dex.method_id(target)?;
        let owner = dex.type_descriptor(method.class_idx.into())?;
        if dex.string(method.name_idx)?.starts_with("$r8$lambda$") {
            if let std::collections::hash_map::Entry::Vacant(e) = bridges.entry(method.class_idx) {
                let Some((idx, _)) = dex.find_class_def_by_type(method.class_idx.into())? else {
                    continue;
                };
                let methods = file
                    .members(idx)?
                    .direct_methods
                    .into_iter()
                    .filter(|m| m.access_flags & 0x1008 == 0x1008)
                    .map(|m| (m.method_idx, m.code_off))
                    .collect::<HashMap<_, _>>();
                e.insert(methods);
            }
            let Some(&off) = bridges[&method.class_idx].get(&target) else {
                continue;
            };
            let Some(inner) = static_forward(file, off)? else {
                continue;
            };
            target = inner;
            method = dex.method_id(target)?;
        }
        let name = dex.string(method.name_idx)?;
        let descriptor = dex.proto_descriptor(method.proto_idx.into())?;
        if !name.contains("$lambda$")
            || !descriptor.starts_with("()")
            || dex.type_descriptor(method.class_idx.into())? != owner
        {
            continue;
        }
        let owner = internal(&owner).to_string();
        let target = MemberRef {
            class_name: owner.as_str().into(),
            name: name.into(),
            descriptor: descriptor.into(),
        };
        map.insert(
            c.name().into(),
            Lambda {
                owner,
                interface,
                target,
            },
        );
    }
    Ok(map)
}
