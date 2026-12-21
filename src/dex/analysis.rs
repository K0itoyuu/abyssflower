use super::{invalid, DexFile};
use crate::Result;
use droidsaw_dex::{
    cfg::Cfg,
    ids::MethodIdx,
    ssa::SsaBody,
    structure,
    types::{infer_types, TypeEnv},
    DexFile as Model,
};

/// One semantic model per active DEX. All IDs in `model` belong to this file.
pub struct DexAnalysis<'a> {
    pub file: &'a DexFile,
    pub model: Model,
    pub(super) lambdas: std::collections::HashMap<String, super::desugar::Lambda>,
}

pub struct MethodAnalysis {
    pub cfg: Cfg,
    pub ssa: SsaBody,
    pub types: TypeEnv,
}

impl MethodAnalysis {
    pub fn terminator(&self, id: crate::cfg::BlockId) -> Option<crate::ir::Terminator> {
        use crate::ir::Terminator;
        use droidsaw_dex::{cfg::EdgeKind, opcodes::Opcode};
        let block = self.cfg.blocks.get(id as usize)?;
        let last = block.instructions.last()?;
        let mut taken = None;
        let mut fallthrough = None;
        let mut cases = Vec::new();
        let mut default = None;
        for edge in &block.successors {
            let target = edge.target.0;
            match edge.kind {
                EdgeKind::Branch => taken = Some(target),
                EdgeKind::FallThrough => fallthrough = Some(target),
                EdgeKind::SwitchCase(key) => cases.push((key, target)),
                EdgeKind::SwitchDefault => default = Some(target),
                EdgeKind::ExceptionHandler(_) | EdgeKind::ExceptionCatchAll => {}
            }
        }
        Some(match last.op {
            Opcode::Throw => Terminator::Throw,
            Opcode::Return | Opcode::ReturnVoid | Opcode::ReturnObject | Opcode::ReturnWide => {
                Terminator::Return
            }
            Opcode::PackedSwitch | Opcode::SparseSwitch => Terminator::Switch {
                cases,
                default: default?,
            },
            _ => match (taken, fallthrough) {
                (Some(taken), Some(fallthrough)) => Terminator::Branch { taken, fallthrough },
                (Some(to), None) | (None, Some(to)) => Terminator::Goto(to),
                _ => return None,
            },
        })
    }
    pub fn structured(&self) -> structure::Stmt {
        let body = structure::structure(&self.ssa, &self.cfg);
        structure::wrap_try_catch(body, &self.cfg, &self.ssa)
    }
}

impl<'a> DexAnalysis<'a> {
    pub(super) fn new(file: &'a DexFile) -> Result<Self> {
        let model = match file.format() {
            super::DexFormat::Container { header_offset, .. } => {
                let bytes = super::container::analysis_bytes(
                    file.backing.bytes(),
                    header_offset as usize,
                    file.header(),
                )?;
                Model::parse(&bytes, None)?
            }
            _ => Model::parse(file.backing.bytes(), None)?,
        };
        Ok(Self {
            file,
            model,
            lambdas: super::desugar::discover(file)?,
        })
    }
    /// Lift directly from Dalvik registers and SSA into the shared method graph.
    pub fn method_ir(
        &self,
        method: &asc_dex::class_data::EncodedMethod,
    ) -> Result<crate::ir::MethodIr> {
        let dex = self.file.view();
        let id = dex.method_id(method.method_idx)?;
        let descriptor = dex.proto_descriptor(id.proto_idx.into())?;
        let (mut ir, _, _) =
            super::lower::method(self, method, &descriptor, &mut Vec::new(), &mut Vec::new())?;
        ir.fold_temporaries();
        Ok(ir)
    }
    /// Expose class metadata, semantic bodies and an optional instruction
    /// view for tools that inspect the legacy JVM pattern representation.
    pub fn lower_class(&self, index: u32) -> Result<crate::ClassFile> {
        let class = self
            .file
            .classes()
            .get(index as usize)
            .ok_or_else(|| invalid("class index out of range"))?;
        let annotation = super::kotlin::metadata(&self.file.view(), class)?;
        super::kotlin::lift(self.file, class, annotation, Some(self))
    }
    pub fn method(&self, method: &asc_dex::class_data::EncodedMethod) -> Result<MethodAnalysis> {
        let code = self
            .model
            .code_items
            .get(&method.code_off)
            .ok_or_else(|| invalid(format!("missing code at {}", method.code_off)))?;
        if !code.invariant_violations.is_empty() {
            return Err(invalid("invalid DEX code item"));
        }
        let cfg = Cfg::build(code)?;
        let ssa = SsaBody::build(code, &cfg)?;
        let types = infer_types(
            &self.model,
            MethodIdx(method.method_idx),
            &ssa,
            code,
            &cfg,
            method.access_flags & 8 != 0,
        );
        Ok(MethodAnalysis { cfg, ssa, types })
    }
}
