//! Convert DEX Kotlin metadata and member descriptors to the same input model
//! as the class-file frontend. Keep associated classes together across shards.
use super::{invalid, lower, ClassLocation, DexAnalysis, DexClass};
use crate::{
    classfile::{
        attribute::{Annotation, Attribute, ConstantValueAttribute, ElementValue},
        constant_pool::{ConstantPool, CpEntry},
        member::{Field, Method},
    },
    kotlin::metadata::parse_kotlin_metadata,
    ClassFile, Result,
};
use asc_dex::{
    annotations::{parse_annotation_set, AnnotationsDirectory},
    encoded::{parse_annotation_item, EncodedValue},
    Dex, NO_INDEX,
};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::Arc,
};

fn value(dex: &Dex<'_>, v: &EncodedValue) -> Result<ElementValue> {
    Ok(match v {
        EncodedValue::String(i) => ElementValue::String(dex.string(*i)?),
        EncodedValue::Primitive { .. } => {
            ElementValue::Int(v.as_i64().ok_or_else(|| invalid("non-integer metadata"))? as i32)
        }
        EncodedValue::Array(a) => {
            ElementValue::Array(a.iter().map(|i| value(dex, i)).collect::<Result<_>>()?)
        }
        _ => return Err(invalid("unsupported metadata value")),
    })
}

pub(super) fn metadata(dex: &Dex<'_>, class: &DexClass) -> Result<Option<Annotation>> {
    let off = class.definition.annotations_off;
    if off == 0 {
        return Ok(None);
    }
    let dir = AnnotationsDirectory::parse(dex.buf(), off as usize)?;
    if dir.class_annotations_off == 0 {
        return Ok(None);
    }
    for off in parse_annotation_set(dex.buf(), dir.class_annotations_off as usize)? {
        let (item, _) = parse_annotation_item(dex.buf(), off as usize)?;
        let a = item.annotation;
        let type_descriptor = dex.type_descriptor(a.type_idx)?;
        if type_descriptor != "Lkotlin/Metadata;" {
            continue;
        }
        let elements = a
            .elements
            .iter()
            .map(|(i, v)| Ok((dex.string(*i)?, value(dex, v)?)))
            .collect::<Result<_>>()?;
        let annotation = Annotation {
            type_descriptor,
            elements,
        };
        if parse_kotlin_metadata(std::slice::from_ref(&annotation)).is_none() {
            return Err(crate::DecompileError::InvalidKotlinMetadata);
        }
        return Ok(Some(annotation));
    }
    Ok(None)
}

pub(super) fn internal(s: &str) -> &str {
    s.strip_prefix('L')
        .and_then(|d| d.strip_suffix(';'))
        .unwrap_or(s)
}

fn static_value(dex: &Dex<'_>, v: &EncodedValue) -> Result<Option<CpEntry>> {
    use asc_dex::encoded::{VALUE_DOUBLE, VALUE_FLOAT, VALUE_LONG};
    Ok(match v {
        EncodedValue::String(i) => Some(CpEntry::String(dex.string(*i)?.into())),
        EncodedValue::Boolean(b) => Some(CpEntry::Integer(i32::from(*b))),
        EncodedValue::Primitive { kind, .. } => match *kind {
            VALUE_FLOAT => v.as_f32().map(CpEntry::Float),
            VALUE_DOUBLE => v.as_f64().map(CpEntry::Double),
            VALUE_LONG => v.as_i64().map(CpEntry::Long),
            _ => v.as_i64().map(|n| CpEntry::Integer(n as i32)),
        },
        _ => None,
    })
}
pub(super) fn lift(
    file: &super::DexFile,
    class: &DexClass,
    annotation: Option<Annotation>,
    analysis: Option<&DexAnalysis<'_>>,
) -> Result<ClassFile> {
    lift_class(file, class, annotation, analysis, View::Inspect)
}

pub(super) fn java_class(analysis: &DexAnalysis<'_>, class: &DexClass) -> Result<ClassFile> {
    lift_class(analysis.file, class, None, Some(analysis), View::Java)
}

enum View {
    Inspect,
    Java,
    Kotlin { defer: bool },
}

/// Ordinary Kotlin bodies use the compatibility view and only need the
/// register graph when expression recovery fails. Keep cross-shard pairs,
/// function objects (also rendered in isolation) and enum initializers eager.
fn defer_fallbacks(class: &DexClass, annotation: &Annotation) -> bool {
    use crate::kotlin::metadata::ClassKind;
    if class.definition.interfaces_off != 0 {
        return false;
    }
    !parse_kotlin_metadata(std::slice::from_ref(annotation))
        .and_then(|metadata| metadata.class)
        .is_some_and(|c| {
            c.companion_object_name.is_some() || c.flags.class_kind() == ClassKind::CompanionObject
        })
}

fn needed_for_declaration(ir: &crate::ir::MethodIr) -> bool {
    // inlined_log_tag searches the host's register graphs, including methods
    // that are never rendered as standalone declarations.
    ir.blocks.iter().flat_map(|b| &b.instructions).any(|op| {
        use crate::ir::{Expr, IrInstruction};
        matches!(op, IrInstruction::Effect(Expr::Invoke {owner,..}) | IrInstruction::Assign{value: Expr::Invoke{owner,..},..} if owner.ends_with("Log"))
    })
}

pub(super) fn kotlin_class(
    analysis: &DexAnalysis<'_>,
    class: &DexClass,
    annotation: Annotation,
    low_memory: bool,
) -> Result<ClassFile> {
    let defer = low_memory && defer_fallbacks(class, &annotation);
    lift_class(
        analysis.file,
        class,
        Some(annotation),
        Some(analysis),
        View::Kotlin { defer },
    )
}

fn lift_class(
    file: &super::DexFile,
    class: &DexClass,
    annotation: Option<Annotation>,
    analysis: Option<&DexAnalysis<'_>>,
    view: View,
) -> Result<ClassFile> {
    let dex = file.view();
    let def = &class.definition;
    let mut attributes = Vec::new();
    if let Some(a) = annotation {
        let mut annotations = vec![a];
        if def.annotations_off != 0 {
            let dir = AnnotationsDirectory::parse(dex.buf(), def.annotations_off as usize)?;
            if dir.class_annotations_off != 0 {
                for off in parse_annotation_set(dex.buf(), dir.class_annotations_off as usize)? {
                    let (item, _) = parse_annotation_item(dex.buf(), off as usize)?;
                    if item.visibility != asc_dex::encoded::VISIBILITY_RUNTIME {
                        continue;
                    }
                    let type_descriptor = dex.type_descriptor(item.annotation.type_idx)?;
                    if !type_descriptor.starts_with("Lkotlin/")
                        && !type_descriptor.starts_with("Ljava/lang/annotation/")
                        && !type_descriptor.starts_with("Ldalvik/")
                    {
                        let elements = item
                            .annotation
                            .elements
                            .iter()
                            .filter_map(|(idx, v)| {
                                Some((dex.string(*idx).ok()?, value(&dex, v).ok()?))
                            })
                            .collect();
                        annotations.push(Annotation {
                            type_descriptor,
                            elements,
                        });
                    }
                }
            }
        }
        attributes.push(Attribute::RuntimeVisibleAnnotations(annotations));
    }
    if def.source_file_idx != NO_INDEX {
        attributes.push(Attribute::SourceFile(dex.string(def.source_file_idx)?));
    }
    let data = file.members(class.index)?;
    let mut pool = Vec::new();
    let mut methods = Vec::with_capacity(data.direct_methods.len() + data.virtual_methods.len());
    let mut bootstraps = Vec::new();
    for m in data.methods() {
        let method = dex.method_id(m.method_idx)?;
        let name = dex.string(method.name_idx)?;
        let descriptor = dex.proto_descriptor(method.proto_idx.into())?;
        let mut attributes = Vec::new();
        if let Some(analysis) = analysis.filter(|_| m.code_off != 0) {
            let bootstraps_before = bootstraps.len();
            let (mut ir, locals, stack) =
                lower::method(analysis, m, &descriptor, &mut pool, &mut bootstraps).map_err(
                    |e| invalid(format!("{}->{name}{descriptor}: {e}", class.descriptor)),
                )?;
            // Declaration and bootstrap matchers also inspect constructors,
            // accessors, bridges and synthetic methods outside body rendering.
            let pattern_view = match view {
                View::Java => false,
                View::Inspect => true,
                View::Kotlin { .. } => {
                    name.starts_with('<')
                        || name.contains('$')
                        || name.starts_with("get")
                        || name.starts_with("set")
                        || name.starts_with("is")
                        || m.access_flags & 0x1040 != 0
                        || !crate::kotlin::body_writer::direct_body(&ir)
                }
            };
            if pattern_view {
                let code = super::compat::schedule(&ir, &mut pool, locals, stack)?;
                attributes.push(Attribute::Code(code));
            }
            ir.fold_temporaries();
            // Code suffices on the common path. Drop the graph here; a failed
            // stack recovery may recreate it from the still-live DEX model.
            // Bootstraps refer to class-local indices, so retain those graphs.
            let deferred = matches!(view, View::Kotlin { defer: true })
                && pattern_view
                && name != "<clinit>"
                && name != "invokeSuspend"
                && bootstraps.len() == bootstraps_before
                && !crate::kotlin::body_writer::direct_body(&ir)
                && !needed_for_declaration(&ir);
            if !deferred {
                if matches!(view, View::Kotlin { .. }) {
                    ir.compact();
                }
                attributes.push(Attribute::MethodIr(ir.into()));
            }
            attributes.shrink_to_fit();
        }
        methods.push(Method {
            access_flags: m.access_flags as u16,
            name,
            descriptor,
            attributes,
        });
    }
    if !bootstraps.is_empty() {
        attributes.push(Attribute::BootstrapMethods(bootstraps));
    }
    let constants = if def.static_values_off != 0 {
        asc_dex::encoded::parse_array(dex.buf(), def.static_values_off as usize)?.0
    } else {
        Vec::new()
    };
    if constants.len() > data.static_fields.len() {
        return Err(invalid("more static values than fields"));
    }
    let fields = data
        .static_fields
        .iter()
        .chain(&data.instance_fields)
        .enumerate()
        .map(|(pos, f)| {
            let field = dex.field_id(f.field_idx)?;
            let mut attributes = Vec::new();
            if let Some(entry) = constants
                .get(pos)
                .map(|v| static_value(&dex, v))
                .transpose()?
                .flatten()
            {
                pool.push(entry);
                attributes.push(Attribute::ConstantValue(ConstantValueAttribute {
                    constant_value_index: u16::try_from(pool.len())
                        .map_err(|_| invalid("too many class constants"))?,
                }));
            }
            Ok(Field {
                access_flags: f.access_flags as u16,
                name: dex.string(field.name_idx)?,
                descriptor: dex.type_descriptor(field.type_idx.into())?,
                attributes,
            })
        })
        .collect::<Result<_>>()?;
    let class_name = |i| Ok(internal(&dex.type_descriptor(i)?).to_string());
    let super_class = (def.superclass_idx != NO_INDEX)
        .then(|| class_name(def.superclass_idx))
        .transpose()?;
    let interfaces = dex
        .type_list(def.interfaces_off)?
        .into_iter()
        .map(|i| class_name(i.into()))
        .collect::<Result<_>>()?;
    Ok(ClassFile {
        minor_version: 0,
        major_version: 52,
        access_flags: def.access_flags as u16,
        this_class: class.name().to_string(),
        super_class,
        interfaces,
        attributes,
        constant_pool: ConstantPool::from_resolved(pool),
        fields,
        methods,
    })
}

/// Signature-only declarations shared between shards of one decompilation.
/// Non-Kotlin classes use one bit each. Bound positive entries by both the
/// number of classes and the number of members, independently of APK size.
#[derive(Default)]
pub(super) struct OwnerCache {
    absent: HashMap<usize, Vec<bool>>,
    entries: HashMap<ClassLocation, Arc<ClassFile>>,
    order: VecDeque<ClassLocation>,
    members: usize,
}

impl OwnerCache {
    fn insert(&mut self, loc: ClassLocation, class: &Arc<ClassFile>) {
        const CLASSES: usize = 2048;
        const MEMBERS: usize = 16384;
        let cost = class.methods.len() + class.fields.len();
        if cost > MEMBERS {
            return;
        }
        while self.entries.len() >= CLASSES || self.members + cost > MEMBERS {
            let old = self.order.pop_front().expect("non-empty owner cache");
            let removed = self.entries.remove(&old).expect("cached declaration");
            self.members -= removed.methods.len() + removed.fields.len();
        }
        self.members += cost;
        self.entries.insert(loc, Arc::clone(class));
        self.order.push_back(loc);
    }

    pub(super) fn resolve(
        &mut self,
        repo: &super::DexRepository,
        classes: &[ClassFile],
    ) -> Result<Vec<Arc<ClassFile>>> {
        let mut names = BTreeSet::new();
        for class in classes {
            let mut name = class.this_class.as_str();
            while let Some((host, _)) = name.rsplit_once('$') {
                names.insert(host);
                name = host;
            }
            for entry in class.constant_pool.entries() {
                if let CpEntry::Fieldref(r)
                | CpEntry::Methodref(r)
                | CpEntry::InterfaceMethodref(r) = entry
                {
                    names.insert(r.class_name.as_ref());
                }
            }
        }
        for class in classes {
            names.remove(class.this_class.as_str());
        }
        let mut owners = names
            .into_iter()
            .filter_map(|n| repo.find(n))
            .collect::<Vec<_>>();
        owners.sort_by_key(|loc| loc.dex_id);
        let mut result = Vec::new();
        for group in owners.chunk_by(|a, b| a.dex_id == b.dex_id) {
            // Defer mapping (and 041 header normalization) until the first miss.
            let mut scoped = None;
            for &loc in group {
                let index = loc.class_index as usize;
                if self.absent.get(&loc.dex_id).is_some_and(|bits| bits[index]) {
                    continue;
                }
                if let Some(class) = self.entries.get(&loc) {
                    result.push(Arc::clone(class));
                    continue;
                }
                let file = match &scoped {
                    Some(file) => file,
                    None => scoped.insert(repo.files[loc.dex_id].scoped()?),
                };
                let c = &file.classes()[index];
                if let Ok(Some(annotation)) = metadata(&file.view(), c) {
                    let class = Arc::new(lift(file, c, Some(annotation), None)?);
                    self.insert(loc, &class);
                    result.push(class);
                } else {
                    self.absent
                        .entry(loc.dex_id)
                        .or_insert_with(|| vec![false; file.classes().len()])[index] = true;
                }
            }
        }
        Ok(result)
    }
}
