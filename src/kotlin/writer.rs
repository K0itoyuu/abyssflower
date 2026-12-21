use super::body_writer::{
    decompile_kotlin_body_in_group, decompile_kotlin_function_object,
    decompile_kotlin_suspend_lambda, kotlinize_lambda_bootstrap, kt_render_expr,
    split_top_level_arguments,
};
use super::metadata::*;
use super::types::*;
/// Kotlin source writer — generates Kotlin source from ClassFile + KotlinMetadata.
///
/// Handles: data class, object, companion object, sealed class, enum class,
/// val/var properties, fun with receiver, suspend/inline/infix modifiers,
/// nullable types, when expressions, lambda syntax.
use crate::classfile::attribute::Attribute;
use crate::classfile::constant_pool::CpEntry;
use crate::classfile::instruction::InsnKind;
use crate::classfile::opcodes::opc;
use crate::classfile::ClassFile;
use crate::codegen::class_writer::build_lambda_bootstrap;
use crate::codegen::render_context::RenderContext;
use crate::ir::{ConstExpr, ConstValue, Expr, FieldDir, LambdaBootstrap};
use crate::types::descriptor::MethodDescriptor;
use crate::types::java_type::{JavaType, TypeKind};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KotlinSourceUnit {
    pub class_name: String,
    pub source: String,
}

type RegisterFallback<'a> = dyn Fn(&ClassFile, &crate::classfile::member::Method) -> Option<crate::ir::MethodIr>
    + Sync
    + 'a;

pub(crate) struct KotlinGroupContext<'a> {
    pub(crate) register_fallback: Option<&'a RegisterFallback<'a>>,
    classes: Vec<&'a ClassFile>,
    by_name: HashMap<&'a str, &'a ClassFile>,
    function_objects: OnceLock<Vec<(String, String, usize)>>,
    metadata: HashMap<&'a str, KotlinMetadata>,
    enum_mappings: OnceLock<HashMap<(String, String), HashMap<i32, String>>>,
    lambda_bootstraps: HashMap<&'a str, OnceLock<Arc<HashMap<u16, LambdaBootstrap>>>>,
    initializer_values: HashMap<&'a str, OnceLock<HashMap<String, String>>>,
}

/// Expand straight-line temporaries used to index a synthetic enum array.
/// Restrict the substitutions to the static field reads, constants and ordinal
/// calls that make up compiler-generated mapping code.
pub(super) fn resolve_enum_locals(expr: &mut Expr, stmts: &[Expr]) {
    let mut locals = HashMap::new();
    for stmt in stmts {
        if let Expr::Assign { lhs, rhs } = stmt {
            if let Expr::LocalVar(local) = lhs.as_ref() {
                locals.remove(&local.slot);
                if matches!(
                    rhs.as_ref(),
                    Expr::Const(_)
                        | Expr::Field {
                            dir: FieldDir::Get,
                            object: None,
                            ..
                        }
                ) || matches!(rhs.as_ref(),Expr::Invoke{name,..} if name=="ordinal")
                {
                    let mut value = rhs.as_ref().clone();
                    substitute_initializer_locals(&mut value, &locals);
                    locals.insert(local.slot, value);
                }
            }
        }
    }
    substitute_initializer_locals(expr, &locals);
}
impl<'a> KotlinGroupContext<'a> {
    pub(crate) fn new(classes: &'a [ClassFile]) -> Self {
        Self::with_owners(classes, &[])
    }

    pub(crate) fn with_owners(local: &'a [ClassFile], owners: &'a [Arc<ClassFile>]) -> Self {
        let classes: Vec<_> = local.iter().chain(owners.iter().map(Arc::as_ref)).collect();
        Self {
            register_fallback: None,
            by_name: classes
                .iter()
                .map(|&class| (class.this_class.as_str(), class))
                .collect(),
            function_objects: OnceLock::new(),
            metadata: classes
                .par_iter()
                .filter_map(|class| {
                    Some((
                        class.this_class.as_str(),
                        parse_kotlin_metadata(get_kotlin_annotations(class)?)?,
                    ))
                })
                .collect(),
            enum_mappings: OnceLock::new(),
            lambda_bootstraps: classes
                .iter()
                .map(|class| (class.this_class.as_str(), OnceLock::new()))
                .collect(),
            initializer_values: classes
                .iter()
                .map(|class| (class.this_class.as_str(), OnceLock::new()))
                .collect(),
            classes,
        }
    }

    pub(crate) fn get(&self, class_name: &str) -> Option<&'a ClassFile> {
        self.by_name.get(class_name).copied()
    }

    pub(crate) fn metadata(&self, class_name: &str) -> Option<&KotlinMetadata> {
        self.metadata.get(class_name)
    }

    pub(crate) fn lambda_bootstrap(&self, class: &ClassFile) -> Arc<HashMap<u16, LambdaBootstrap>> {
        Arc::clone(
            self.lambda_bootstraps[class.this_class.as_str()].get_or_init(|| {
                let mut bootstraps = build_lambda_bootstrap(class);
                kotlinize_lambda_bootstrap(class, &mut bootstraps);
                Arc::new(bootstraps)
            }),
        )
    }

    fn initializer_value(&self, class: &ClassFile, name: &str) -> Option<String> {
        self.initializer_values[class.this_class.as_str()]
            .get_or_init(|| {
                let bootstraps = self.lambda_bootstrap(class);
                let initializers = class
                    .methods
                    .iter()
                    .filter(|method| method.is_constructor() || method.name == "<clinit>")
                    .filter_map(|method| {
                        let code = method.code()?;
                        let mut names = self
                            .metadata(&class.this_class)
                            .and_then(|m| m.class.as_ref())
                            .and_then(|cls| {
                                cls.constructors.iter().find(|ctor| {
                                    ctor.jvm_signature
                                        .as_ref()
                                        .and_then(|s| s.descriptor.as_deref())
                                        == Some(&method.descriptor)
                                })
                            })
                            .map(|ctor| {
                                ctor.value_parameters
                                    .iter()
                                    .map(|p| kotlin_identifier(&p.name))
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        if method.is_constructor()
                            && method.descriptor.starts_with("(Ljava/lang/String;I")
                            && self
                                .metadata(&class.this_class)
                                .and_then(|m| m.class.as_ref())
                                .is_some_and(|cls| cls.flags.class_kind() == ClassKind::EnumClass)
                        {
                            names.splice(..0, [String::new(), String::new()]);
                        }
                        let context = RenderContext::for_method(
                            code,
                            class,
                            method.is_static(),
                            &method.descriptor,
                            &names,
                        )
                        .with_shared_lambda_bootstrap(Arc::clone(&bootstraps));
                        Some((method, context.simulate(&code.instructions, vec![])))
                    });
                let mut values = HashMap::new();
                for (method, result) in initializers {
                    let mut recovered = recover_field_values(
                        &result.stmts,
                        &class.this_class,
                        &method.descriptor,
                        method.is_static(),
                        self,
                    );
                    for field in class
                        .fields
                        .iter()
                        .filter(|field| field.is_static() == method.is_static())
                    {
                        if values.contains_key(&field.name) {
                            continue;
                        }
                        let value = recovered.remove(&field.name).or_else(|| {
                            recover_run_catching_class_probe(class, method, &field.name)
                        });
                        if let Some(value) = value {
                            values.insert(field.name.clone(), value);
                        }
                    }
                }
                values
            })
            .get(name)
            .cloned()
    }

    pub(crate) fn enum_mapping(&self, owner: &str, field: &str) -> Option<&HashMap<i32, String>> {
        self.enum_mappings
            .get_or_init(|| {
                let mut mappings = HashMap::<(String, String), HashMap<i32, String>>::new();
                for &class in &self.classes {
                    // Every accepted entry below is indexed by an ordinal() call.
                    if !class.constant_pool.entries().any(|entry| matches!(entry,
                        CpEntry::Methodref(r) | CpEntry::InterfaceMethodref(r) if r.name.as_ref() == "ordinal")) {
                        continue;
                    }
                    let Some(code) = class
                        .methods
                        .iter()
                        .find(|method| method.name == "<clinit>")
                        .and_then(|method| method.code())
                    else {
                        continue;
                    };
                    let cfg = crate::cfg::builder::build(code);
                    let context = RenderContext::new(code, class, true);
                    let mut local_mappings = HashMap::<u16, HashMap<i32, String>>::new();
                    let mut exported_arrays = Vec::new();
                    for block in cfg.real_blocks() {
                        let statements = context.simulate(&block.instructions, vec![]).stmts;
                        for (i, statement) in statements.iter().enumerate() {
                            let mut statement = statement.clone();
                            if matches!(statement, Expr::ArrayStore { .. }) {
                                resolve_enum_locals(&mut statement, &statements[..i]);
                            }
                            if let Expr::Field {
                                dir: FieldDir::Put,
                                owner,
                                name,
                                value: Some(value),
                                ..
                            } = &statement
                            {
                                if let Expr::LocalVar(local) = value.as_ref() {
                                    exported_arrays.push((owner.clone(), name.clone(), local.slot));
                                }
                            }
                            let Expr::ArrayStore {
                                array,
                                index,
                                value,
                            } = statement
                            else {
                                continue;
                            };
                            let Expr::Invoke {
                                name: ordinal,
                                object: Some(constant),
                                ..
                            } = *index
                            else {
                                continue;
                            };
                            let Expr::Field {
                                owner: enum_owner,
                                name: entry,
                                object: None,
                                ..
                            } = *constant
                            else {
                                continue;
                            };
                            let Expr::Const(ConstExpr {
                                value: ConstValue::Int(value),
                                ..
                            }) = *value
                            else {
                                continue;
                            };
                            if ordinal == "ordinal" {
                                let label = format!(
                                    "{}.{}",
                                    kotlin_class_name(&enum_owner),
                                    kotlin_identifier(&entry)
                                );
                                match *array {
                                    Expr::Field {
                                        owner,
                                        name,
                                        object: None,
                                        ..
                                    } => {
                                        mappings
                                            .entry((owner, name))
                                            .or_default()
                                            .insert(value, label);
                                    }
                                    Expr::LocalVar(local) => {
                                        local_mappings
                                            .entry(local.slot)
                                            .or_default()
                                            .insert(value, label);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    for (owner, name, slot) in exported_arrays {
                        if let Some(values) = local_mappings.remove(&slot) {
                            mappings.insert((owner, name), values);
                        }
                    }
                }
                mappings
            })
            .get(&(owner.to_owned(), field.to_owned()))
    }

    pub(crate) fn function_objects(&self) -> &[(String, String, usize)] {
        self.function_objects.get_or_init(|| {
            self.classes
                .iter()
                .filter_map(|class| {
                    let (lambda, capture_count) = decompile_kotlin_function_object(class)?;
                    Some((
                        format!("{}(", kotlin_class_name(&class.this_class)),
                        lambda,
                        capture_count,
                    ))
                })
                .collect()
        })
    }
}

/// Check if a class file is a Kotlin class (has @kotlin/Metadata).
pub fn is_kotlin_class(cf: &ClassFile) -> bool {
    get_kotlin_annotations(cf).is_some()
}

/// Get RuntimeVisibleAnnotations from a class file.
fn get_kotlin_annotations(cf: &ClassFile) -> Option<&[crate::classfile::attribute::Annotation]> {
    for attr in &cf.attributes {
        if let Attribute::RuntimeVisibleAnnotations(anns) = attr {
            if anns
                .iter()
                .any(|a| a.type_descriptor == "Lkotlin/Metadata;")
            {
                return Some(anns);
            }
        }
    }
    None
}

/// Main entry: render a Kotlin class file to Kotlin source.
pub fn render_kotlin_class(cf: &ClassFile) -> String {
    let context = KotlinGroupContext::new(std::slice::from_ref(cf));
    render_kotlin_class_with_backing(cf, None, &context)
}

fn render_kotlin_class_with_backing(
    cf: &ClassFile,
    backing: Option<&ClassFile>,
    context: &KotlinGroupContext<'_>,
) -> String {
    try_render_kotlin_class_with_backing(cf, backing, context).unwrap_or_else(|| {
        if is_kotlin_class(cf) {
            String::from("// Failed to parse Kotlin metadata\n")
        } else {
            String::from("// Not a Kotlin class\n")
        }
    })
}

/// Render related Kotlin class files as source-level units. Synthetic classes
/// are consumed as implementation details; nested/companion declarations are
/// inserted into their host and multi-file parts are merged into the facade.
pub fn render_kotlin_group(classes: &[ClassFile]) -> Vec<KotlinSourceUnit> {
    let context = KotlinGroupContext::new(classes);
    let mut units = Vec::new();
    let result: Result<(), std::convert::Infallible> =
        render_kotlin_group_into(classes, &context, |unit| {
            units.push(unit);
            Ok(())
        });
    match result {
        Ok(()) => units,
        Err(never) => match never {},
    }
}

struct Entry<'a> {
    class: &'a ClassFile,
    metadata: &'a KotlinMetadata,
}

pub(crate) fn render_kotlin_group_into<E>(
    classes: &[ClassFile],
    context: &KotlinGroupContext<'_>,
    mut emit: impl FnMut(KotlinSourceUnit) -> Result<(), E>,
) -> Result<(), E> {
    let entries: Vec<Entry<'_>> = classes
        .par_iter()
        .filter_map(|class| {
            Some(Entry {
                class,
                metadata: context.metadata(&class.this_class)?,
            })
        })
        .collect();
    let available: std::collections::HashSet<&str> = entries
        .iter()
        .map(|entry| entry.class.this_class.as_str())
        .collect();
    let mut groups = BTreeMap::<String, Vec<Entry<'_>>>::new();
    for entry in entries {
        let root = match entry.metadata.kind {
            MetadataKind::SyntheticClass => continue,
            MetadataKind::MultiFilePart => multi_file_facade_name(entry.class, entry.metadata),
            MetadataKind::Class => {
                let mut class = entry.class;
                let mut root = class.this_class.clone();
                let mut skip = false;
                while let Some(host) = immediate_kotlin_host(class) {
                    if !available.contains(host.as_str()) {
                        skip = nearest_available_host(&host, &available).is_some();
                        break;
                    }
                    root = host;
                    class = context.get(&root).unwrap();
                }
                if skip {
                    continue;
                }
                root
            }
            _ => entry.class.this_class.clone(),
        };
        groups.entry(root).or_default().push(entry);
    }
    let groups = groups.into_values().collect::<Vec<_>>();
    for batch in groups.chunks(rayon::current_num_threads().clamp(1, 16)) {
        let rendered = batch
            .par_iter()
            .map(|entries| render_entries(entries, context, &available))
            .collect::<Vec<_>>();
        for unit in rendered.into_iter().flatten() {
            emit(unit)?;
        }
    }
    Ok(())
}

fn render_entries(
    entries: &[Entry<'_>],
    context: &KotlinGroupContext<'_>,
    available: &HashSet<&str>,
) -> Vec<KotlinSourceUnit> {
    let fragments = entries
        .par_iter()
        .map(|entry| render_fragment(entry, context, |name| available.contains(name)))
        .collect();
    merge_fragments(fragments)
}

// Large multidex archives keep text for split declarations, never the owning
// method graphs. Link by binary name only once every shard in a family is read.
#[derive(Default)]
pub(crate) struct KotlinFragments {
    families: BTreeMap<String, Vec<RenderedEntry>>,
    multifile: Vec<RenderedEntry>,
}
impl KotlinFragments {
    pub(crate) fn push_shard<E>(
        &mut self,
        classes: &[ClassFile],
        context: &KotlinGroupContext<'_>,
        complete: impl Fn(&str) -> bool,
        mut emit: impl FnMut(KotlinSourceUnit) -> Result<(), E>,
    ) -> Result<(), E> {
        let entries: Vec<_> = classes
            .par_iter()
            .filter_map(|class| {
                let metadata = context.metadata(&class.this_class)?;
                if metadata.kind == MetadataKind::SyntheticClass {
                    return None;
                }
                let entry = Entry { class, metadata };
                let fragment =
                    render_fragment(&entry, context, |name| context.metadata(name).is_some());
                Some((class.this_class.split('$').next().unwrap(), fragment))
            })
            .collect();
        for (family, part) in entries {
            match part {
                RenderedEntry::MultiFileFacade(..) | RenderedEntry::MultiFilePart(..) => {
                    self.multifile.push(part)
                }
                RenderedEntry::Skip => {}
                _ => self
                    .families
                    .entry(family.to_owned())
                    .or_default()
                    .push(part),
            }
        }
        let finished = self
            .families
            .keys()
            .filter(|family| complete(family))
            .cloned()
            .collect::<Vec<_>>();
        for name in finished {
            for unit in merge_fragments(self.families.remove(&name).unwrap()) {
                emit(unit)?;
            }
        }
        Ok(())
    }
    pub(crate) fn finish(self) -> Vec<KotlinSourceUnit> {
        merge_fragments(self.multifile)
    }
}

enum RenderedEntry {
    Skip,
    Unit(String, String),
    Nested(String, String, Option<String>),
    MultiFileFacade(String, String),
    MultiFilePart(String, String),
}

fn render_fragment(
    entry: &Entry<'_>,
    context: &KotlinGroupContext<'_>,
    available: impl Fn(&str) -> bool,
) -> RenderedEntry {
    match entry.metadata.kind {
        MetadataKind::SyntheticClass => RenderedEntry::Skip,
        MetadataKind::MultiFileFacade => RenderedEntry::MultiFileFacade(
            entry.class.this_class.clone(),
            package_prefix(entry.class, entry.metadata),
        ),
        MetadataKind::MultiFilePart => {
            let facade = multi_file_facade_name(entry.class, entry.metadata);
            let body = source_body(&render_kotlin_class_with_backing(
                entry.class,
                None,
                context,
            ));
            RenderedEntry::MultiFilePart(facade, body)
        }
        MetadataKind::Class => {
            let immediate_host = immediate_kotlin_host(entry.class);
            let backing = immediate_host.as_ref().and_then(|host| context.get(host));
            let source = render_kotlin_class_with_backing(entry.class, backing, context);
            if let Some(host) = immediate_host {
                if available(host.as_str()) {
                    let enum_entry = entry
                        .metadata
                        .class
                        .as_ref()
                        .filter(|class| class.flags.class_kind() == ClassKind::EnumEntry)
                        .map(|_| {
                            entry
                                .class
                                .simple_name()
                                .rsplit('$')
                                .next()
                                .unwrap_or(entry.class.simple_name())
                                .to_string()
                        });
                    return RenderedEntry::Nested(host, source, enum_entry);
                }
                // Local/anonymous/inlined implementation classes can have
                // several synthetic `$...` owners that are not emitted as
                // metadata units. If a real outer source unit exists, the
                // implementation class belongs to that unit and must not
                // become a standalone Kotlin file.
                let mut ancestor = host.as_str();
                while let Some((parent, _)) = ancestor.rsplit_once('$') {
                    if available(parent) {
                        return RenderedEntry::Skip;
                    }
                    ancestor = parent;
                }
            }
            RenderedEntry::Unit(entry.class.this_class.clone(), source)
        }
        MetadataKind::FileFacade => RenderedEntry::Unit(
            entry.class.this_class.clone(),
            render_kotlin_class_with_backing(entry.class, None, context),
        ),
    }
}
fn merge_fragments(rendered: Vec<RenderedEntry>) -> Vec<KotlinSourceUnit> {
    let mut units = BTreeMap::<String, String>::new();
    let mut nested = Vec::<(String, String, Option<String>)>::new();
    let mut multi_parts = BTreeMap::<String, Vec<String>>::new();

    for entry in rendered {
        match entry {
            RenderedEntry::Skip => {}
            RenderedEntry::Unit(class_name, source) => {
                units.insert(class_name, source);
            }
            RenderedEntry::Nested(host, source, enum_entry) => {
                nested.push((host, source, enum_entry));
            }
            RenderedEntry::MultiFileFacade(class_name, source) => {
                units.entry(class_name).or_insert(source);
            }
            RenderedEntry::MultiFilePart(facade, body) => {
                multi_parts.entry(facade).or_default().push(body);
            }
        }
    }

    for (facade, parts) in multi_parts {
        let source = units.entry(facade.clone()).or_insert_with(|| {
            let package = facade.rsplit_once('/').map(|(package, _)| package);
            package
                .map(|package| format!("package {}\n\n", kotlin_package_name(package)))
                .unwrap_or_default()
        });
        for part in parts {
            if !source.ends_with('\n') {
                source.push('\n');
            }
            source.push_str(&part);
        }
    }

    for (host, child_source, enum_entry) in nested {
        let Some(host_source) = units.get_mut(&host) else {
            continue;
        };
        let child_body = source_body(&child_source);
        if let Some(entry_name) = enum_entry {
            merge_enum_entry_declaration(host_source, &entry_name, &child_body);
            continue;
        }
        let is_companion = child_body.trim_start().starts_with("companion object ");
        if is_companion {
            *host_source = host_source
                .lines()
                .filter(|line| {
                    let trimmed = line.trim();
                    !(trimmed.starts_with("companion object ") && trimmed.ends_with("{}"))
                })
                .collect::<Vec<_>>()
                .join("\n");
            host_source.push('\n');
        }
        insert_nested_declaration(host_source, &child_body);
    }

    units
        .into_iter()
        .map(|(class_name, source)| KotlinSourceUnit { class_name, source })
        .collect()
}

fn package_prefix(class: &ClassFile, metadata: &KotlinMetadata) -> String {
    metadata
        .package_name
        .clone()
        .or_else(|| extract_package(&class.this_class))
        .map(|package| format!("package {}\n\n", kotlin_package_name(&package)))
        .unwrap_or_default()
}

fn source_body(source: &str) -> String {
    source
        .split_once("\n\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_else(|| source.to_string())
}

fn immediate_kotlin_host(class: &ClassFile) -> Option<String> {
    for attribute in &class.attributes {
        if let Attribute::InnerClasses(classes) = attribute {
            if let Some(info) = classes
                .iter()
                .find(|info| info.inner_class_name.as_deref() == Some(class.this_class.as_str()))
            {
                if let Some(outer) = &info.outer_class_name {
                    return Some(outer.clone());
                }
            }
        }
    }
    class
        .this_class
        .rsplit_once('$')
        .map(|(host, _)| host.to_string())
}

fn nearest_available_host<'a>(
    name: &str,
    available: &std::collections::HashSet<&'a str>,
) -> Option<&'a str> {
    let mut candidate = name;
    loop {
        if let Some(host) = available.get(candidate) {
            return Some(*host);
        }
        candidate = candidate.rsplit_once('$')?.0;
    }
}

pub(crate) fn multi_file_facade_name(class: &ClassFile, metadata: &KotlinMetadata) -> String {
    let facade = metadata.extra_string.as_deref().unwrap_or_else(|| {
        class
            .this_class
            .rsplit('/')
            .next()
            .unwrap_or(&class.this_class)
    });
    if facade.contains('/') {
        facade.to_string()
    } else if let Some((package, _)) = class.this_class.rsplit_once('/') {
        format!("{}/{}", package, facade)
    } else {
        facade.to_string()
    }
}

fn insert_nested_declaration(host: &mut String, child: &str) {
    let declaration = child
        .lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("    {}", line)
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(close) = host.rfind('}') {
        host.insert_str(close, &format!("\n{}\n", declaration));
    } else {
        *host = format!("{} {{\n{}\n}}\n", host.trim_end(), declaration);
    }
}

fn merge_enum_entry_declaration(host: &mut String, entry_name: &str, child: &str) {
    let Some(open) = child.find('{') else {
        return;
    };
    let Some(close) = child.rfind('}') else {
        return;
    };
    if close <= open {
        return;
    }
    let inner = child[open + 1..close].trim_matches(|ch| ch == '\r' || ch == '\n');
    let nonempty = inner
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let common_indent = nonempty
        .iter()
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);

    let mut merged = Vec::new();
    let mut replaced = false;
    for line in host.lines() {
        let trimmed = line.trim();
        let delimiter = if trimmed == format!("{entry_name},") {
            Some(',')
        } else if trimmed == format!("{entry_name};") {
            Some(';')
        } else {
            None
        };
        if let Some(delimiter) = delimiter {
            let leading = &line[..line.len() - line.trim_start().len()];
            merged.push(format!("{leading}{entry_name} {{"));
            for inner_line in inner.lines() {
                if inner_line.trim().is_empty() {
                    merged.push(String::new());
                } else {
                    merged.push(format!(
                        "{leading}    {}",
                        &inner_line[common_indent.min(inner_line.len())..]
                    ));
                }
            }
            merged.push(format!("{leading}}}{delimiter}"));
            replaced = true;
        } else {
            merged.push(line.to_string());
        }
    }
    if replaced {
        *host = merged.join("\n");
        host.push('\n');
    }
}

/// Render a Kotlin class, returning `None` when metadata is absent or invalid.
pub fn try_render_kotlin_class(cf: &ClassFile) -> Option<String> {
    let context = KotlinGroupContext::new(std::slice::from_ref(cf));
    try_render_kotlin_class_with_backing(cf, None, &context)
}

fn try_render_kotlin_class_with_backing(
    cf: &ClassFile,
    backing: Option<&ClassFile>,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    let metadata = context.metadata(&cf.this_class)?;

    let mut out = String::new();

    // Package declaration
    let inferred_package = extract_package(&cf.this_class);
    if let Some(pkg) = metadata
        .package_name
        .as_deref()
        .or(inferred_package.as_deref())
    {
        out.push_str(&format!("package {}\n\n", kotlin_package_name(pkg)));
    }

    match metadata.kind {
        MetadataKind::Class => {
            if let Some(ref cls) = metadata.class {
                render_class_decl(&mut out, cf, cls, backing, context);
            }
        }
        MetadataKind::FileFacade | MetadataKind::MultiFilePart => {
            if let Some(ref pkg) = metadata.package {
                render_file_facade(&mut out, cf, pkg, context);
            }
        }
        MetadataKind::SyntheticClass => {
            // Lambda / synthetic — usually not decompiled standalone
            out.push_str("// Synthetic class (lambda)\n");
        }
        MetadataKind::MultiFileFacade => {
            out.push_str("// Multi-file facade\n");
        }
    }

    Some(out)
}

// ── Class declaration rendering ───────────────────────────────────────────

fn render_class_decl(
    out: &mut String,
    cf: &ClassFile,
    cls: &KClass,
    backing: Option<&ClassFile>,
    context: &KotlinGroupContext<'_>,
) {
    let kind = cls.flags.class_kind();

    // Annotations (skip @kotlin/Metadata and JetBrains nullability)
    render_class_annotations(out, cf);

    // Class header
    let mut header = String::new();

    // Visibility
    let vis = cls.flags.visibility();
    match vis {
        Visibility::Public => {} // default in Kotlin, omit
        Visibility::Private => header.push_str("private "),
        Visibility::Protected => header.push_str("protected "),
        Visibility::Internal => header.push_str("internal "),
        _ => {}
    }

    // Modality
    let modality = cls.flags.modality();
    match modality {
        Modality::Abstract => {
            if kind != ClassKind::Interface && kind != ClassKind::AnnotationClass {
                header.push_str("abstract ");
            }
        }
        Modality::Open => header.push_str("open "),
        Modality::Sealed => header.push_str("sealed "),
        Modality::Final => {} // default
    }

    // Special class modifiers
    if cls.flags.is_data_class() {
        header.push_str("data ");
    }
    if cls.flags.is_inner_class() {
        header.push_str("inner ");
    }
    if cls.flags.is_value_class() {
        header.push_str("value ");
    }
    if cls.flags.is_fun_interface() {
        header.push_str("fun ");
    }

    // Class keyword
    match kind {
        ClassKind::Class => header.push_str("class "),
        ClassKind::Interface => header.push_str("interface "),
        ClassKind::EnumClass => header.push_str("enum class "),
        ClassKind::Object => header.push_str("object "),
        ClassKind::CompanionObject => header.push_str("companion object "),
        ClassKind::AnnotationClass => header.push_str("annotation class "),
        ClassKind::EnumEntry => header.push_str("object "),
    }

    // Class name
    let simple = cf.simple_name();
    // Strip $Companion suffix for companion objects
    let name = simple.rsplit('$').next().unwrap_or(simple);
    header.push_str(&kotlin_identifier(name));

    // Type parameters
    if !cls.type_parameters.is_empty() {
        header.push_str(&render_type_params_decl(&cls.type_parameters));
    }

    // Primary constructor (for data classes and regular classes)
    if cls.flags.is_data_class() || has_primary_constructor(cls) {
        if let Some(primary) = cls.constructors.first() {
            header.push_str(&render_primary_constructor(primary, cls, cf, context));
        }
    }

    // Supertypes
    let supers = render_supertypes(cls, &cls.type_parameters, cf);
    if !supers.is_empty() {
        header.push_str(" : ");
        header.push_str(&supers);
    }

    out.push_str(&header);

    // Body
    let visible_funcs: Vec<_> = cls
        .functions
        .iter()
        .filter(|f| {
            if cls.flags.is_data_class() {
                let name = f.name.as_str();
                !(name == "copy"
                    || name == "toString"
                    || name == "hashCode"
                    || name == "equals"
                    || name.starts_with("component"))
            } else {
                true
            }
        })
        .collect();

    let visible_props: Vec<_> = cls
        .properties
        .iter()
        .filter(|p| {
            if cls.flags.is_data_class() || cls.flags.class_kind() == ClassKind::AnnotationClass {
                let in_ctor = cls
                    .constructors
                    .first()
                    .map(|c| c.value_parameters.iter().any(|vp| vp.name == p.name))
                    .unwrap_or(false);
                !in_ctor
            } else {
                true
            }
        })
        .collect();

    let has_body = !visible_funcs.is_empty()
        || !visible_props.is_empty()
        || !cls.enum_entries.is_empty()
        || cls.companion_object_name.is_some();

    if has_body {
        out.push_str(" {\n");
        render_class_body(out, cf, cls, backing, context);
        out.push_str("}\n");
    } else {
        out.push('\n');
    }
}

fn has_primary_constructor(cls: &KClass) -> bool {
    // A primary constructor has no specific flag in metadata;
    // typically it's the first one if it's not secondary
    !cls.constructors.is_empty()
        && cls.flags.class_kind() != ClassKind::Interface
        && cls.flags.class_kind() != ClassKind::Object
}

fn render_primary_constructor(
    ctor: &KConstructor,
    cls: &KClass,
    cf: &ClassFile,
    context: &KotlinGroupContext<'_>,
) -> String {
    if ctor.value_parameters.is_empty() {
        return String::new();
    }

    let vis = ctor.flags.visibility();
    let vis_str = match vis {
        Visibility::Public => "",
        Visibility::Private => "private constructor",
        Visibility::Protected => "protected constructor",
        Visibility::Internal => "internal constructor",
        _ => "",
    };

    let defaults = extract_constructor_default_values(cf, ctor, context);
    let params: Vec<String> = ctor
        .value_parameters
        .iter()
        .enumerate()
        .map(|(index, p)| {
            let mut s = String::new();

            // Data and annotation constructor parameters declare properties.
            if cls.flags.is_data_class() || cls.flags.class_kind() == ClassKind::AnnotationClass {
                // Check if there's a matching property
                let is_var = cls
                    .properties
                    .iter()
                    .any(|prop| prop.name == p.name && prop.flags.is_var());
                if cls.flags.class_kind() != ClassKind::AnnotationClass && is_var {
                    s.push_str("var ");
                } else {
                    s.push_str("val ");
                }
            }

            s.push_str(&kotlin_identifier(&p.name));
            s.push_str(": ");
            if let Some(ref ty) = p.type_ {
                s.push_str(&render_kotlin_type(ty, &cls.type_parameters));
            } else {
                s.push_str("Any?");
            }

            if p.flags.declares_default_value() {
                if let Some(value) = defaults.get(&index) {
                    s.push_str(" = ");
                    s.push_str(&normalize_default_value(value, p));
                } else {
                    s.push_str(" = TODO(\"unrecovered default value\")");
                }
            }

            s
        })
        .collect();

    if vis_str.is_empty() {
        format!("({})", params.join(", "))
    } else {
        format!(" {}({})", vis_str, params.join(", "))
    }
}

fn render_supertypes(cls: &KClass, type_params: &[KTypeParameter], cf: &ClassFile) -> String {
    let kind = cls.flags.class_kind();
    let supers: Vec<String> = cls
        .supertypes
        .iter()
        .filter(|t| {
            // Filter out kotlin/Any
            if t.class_name.as_deref() == Some("kotlin/Any") {
                return false;
            }
            // Filter out kotlin/Enum for enum classes
            if kind == ClassKind::EnumClass && t.class_name.as_deref() == Some("kotlin/Enum") {
                return false;
            }
            if kind == ClassKind::AnnotationClass
                && t.class_name.as_deref() == Some("kotlin/Annotation")
            {
                return false;
            }
            true
        })
        .map(|t| {
            let mut name = render_kotlin_type(t, type_params);
            if t.class_name.as_deref() == cf.super_class.as_deref()
                && !matches!(kind, ClassKind::Interface | ClassKind::AnnotationClass)
            {
                let arguments = cf
                    .methods
                    .iter()
                    .find(|method| method.is_constructor())
                    .and_then(|constructor| {
                        let names = cls
                            .constructors
                            .first()
                            .map(|ctor| {
                                ctor.value_parameters
                                    .iter()
                                    .map(|parameter| parameter.name.clone())
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        recover_anonymous_super_arguments(cf, constructor, &names)
                    })
                    .unwrap_or_default();
                name.push_str(&format!("({arguments})"));
            }
            name
        })
        .collect();
    supers.join(", ")
}

// ── Class body rendering ──────────────────────────────────────────────────

// JVM enum constructors have two leading parameters that are absent from
// Kotlin source. Match them to the stored entry before dropping either one.
fn enum_arguments(cf: &ClassFile, cls: &KClass) -> HashMap<String, String> {
    use crate::ir::IrInstruction;
    let mut entries = HashMap::new();
    let Some(ctor) = cls
        .constructors
        .first()
        .filter(|c| !c.value_parameters.is_empty())
    else {
        return entries;
    };
    let Some(ir) = cf
        .methods
        .iter()
        .find(|m| m.name == "<clinit>")
        .and_then(|m| m.ir())
    else {
        return entries;
    };
    for block in &ir.blocks {
        let mut locals = HashMap::new();
        for inst in &block.instructions {
            let IrInstruction::Effect(Expr::Field {
                dir: FieldDir::Put,
                owner,
                name,
                object: None,
                value: Some(value),
                ..
            }) = inst
            else {
                if let IrInstruction::Assign { target, value } = inst {
                    locals.remove(&target.slot);
                    if matches!(value, Expr::Const(_) | Expr::Null | Expr::New { .. }) {
                        let mut value = value.clone();
                        substitute_initializer_locals(&mut value, &locals);
                        locals.insert(target.slot, value);
                    }
                }
                continue;
            };
            if owner != &cf.this_class {
                continue;
            }
            let mut init = value.as_ref().clone();
            substitute_initializer_locals(&mut init, &locals);
            let Expr::New {
                class_name, args, ..
            } = init
            else {
                continue;
            };
            let [Expr::Const(ConstExpr {
                value: ConstValue::StringRef(label),
                ..
            }), ordinal, values @ ..] = args.as_slice()
            else {
                continue;
            };
            if class_name != cf.this_class
                || label.as_ref() != name
                || initializer_index(ordinal)
                    .and_then(|i| cls.enum_entries.get(i))
                    .is_none_or(|e| e.name != *name)
                || values.len() != ctor.value_parameters.len()
                || !values
                    .iter()
                    .all(|v| matches!(v, Expr::Const(_) | Expr::Null))
            {
                continue;
            }
            let params = values
                .iter()
                .zip(&ctor.value_parameters)
                .map(|(v, p)| normalize_default_value(&kt_render_expr(v), p))
                .collect::<Vec<_>>();
            entries.insert(name.clone(), format!("({})", params.join(", ")));
        }
    }
    entries
}
fn render_class_body(
    out: &mut String,
    cf: &ClassFile,
    cls: &KClass,
    backing: Option<&ClassFile>,
    context: &KotlinGroupContext<'_>,
) {
    let tp = &cls.type_parameters;
    let in_interface = cls.flags.class_kind() == ClassKind::Interface;

    // Enum entries
    if !cls.enum_entries.is_empty() {
        let arguments = enum_arguments(cf, cls);
        let entries: Vec<String> = cls
            .enum_entries
            .iter()
            .map(|e| {
                let mut name = kotlin_identifier(&e.name);
                if let Some(args) = arguments.get(&e.name) {
                    name.push_str(args);
                }
                name
            })
            .collect();
        out.push_str("    ");
        out.push_str(&entries.join(",\n    "));
        if cls.properties.is_empty() && cls.functions.is_empty() {
            out.push('\n');
        } else {
            out.push_str(";\n\n");
        }
    }

    // Companion object placeholder
    if let Some(ref companion_name) = cls.companion_object_name {
        out.push_str(&format!("    companion object {} {{}}\n\n", companion_name));
    }

    // Properties
    for prop in &cls.properties {
        // Skip properties already declared in primary constructor (data class)
        if cls.flags.is_data_class() || cls.flags.class_kind() == ClassKind::AnnotationClass {
            let in_ctor = cls
                .constructors
                .first()
                .map(|c| c.value_parameters.iter().any(|p| p.name == prop.name))
                .unwrap_or(false);
            if in_ctor {
                continue;
            }
        }
        render_property(out, prop, tp, in_interface, cf, backing, context);
    }

    // Functions
    for func in &cls.functions {
        // Skip auto-generated data class methods
        if cls.flags.is_data_class() {
            let name = func.name.as_str();
            if name == "copy"
                || name == "toString"
                || name == "hashCode"
                || name == "equals"
                || name.starts_with("component")
            {
                continue;
            }
        }
        render_function(out, func, tp, in_interface, cf, context);
    }
}

// ── Property rendering ────────────────────────────────────────────────────

fn render_property(
    out: &mut String,
    prop: &KProperty,
    type_params: &[KTypeParameter],
    in_interface: bool,
    cf: &ClassFile,
    backing: Option<&ClassFile>,
    context: &KotlinGroupContext<'_>,
) {
    let init_val = get_field_initial_value(cf, backing, prop, context);
    let inferred_anonymous_type = init_val
        .as_deref()
        .is_some_and(|value| value.trim_start().starts_with("object"))
        && prop
            .return_type
            .as_ref()
            .is_some_and(kotlin_type_is_anonymous);
    out.push_str("    ");

    // Visibility
    let vis = prop.flags.visibility();
    match vis {
        Visibility::Private => out.push_str("private "),
        Visibility::Protected => out.push_str("protected "),
        Visibility::Internal => out.push_str("internal "),
        _ => {}
    }

    // Modifiers
    if prop.flags.is_const() && init_val.is_some() && !prop.flags.is_delegated() {
        out.push_str("const ");
    }
    if prop.flags.is_lateinit() {
        out.push_str("lateinit ");
    }

    // Modality (suppress abstract in interfaces)
    if !in_interface {
        match prop.flags.modality() {
            Modality::Abstract => out.push_str("abstract "),
            Modality::Open => out.push_str("open "),
            Modality::Sealed => out.push_str("sealed "),
            Modality::Final => {}
        }
    } else if prop.flags.modality() == Modality::Open {
        out.push_str("open ");
    }

    // val/var
    if prop.flags.is_var() {
        out.push_str("var ");
    } else {
        out.push_str("val ");
    }

    // Type parameters
    if !prop.type_parameters.is_empty() {
        out.push_str(&render_type_params_decl(&prop.type_parameters));
        out.push(' ');
    }

    // Extension receiver
    if let Some(ref recv) = prop.receiver_type {
        let receiver = render_kotlin_type(recv, type_params);
        if receiver.contains(" -> ") {
            out.push_str(&format!("({receiver})"));
        } else {
            out.push_str(&receiver);
        }
        out.push('.');
    }

    // Name
    out.push_str(&kotlin_identifier(&prop.name));

    // Anonymous object types cannot be named in Kotlin source.  Their
    // property type is inferred from the object expression.
    if !inferred_anonymous_type {
        out.push_str(": ");
        if let Some(ref ty) = prop.return_type {
            out.push_str(&render_kotlin_type(ty, type_params));
        } else {
            out.push_str("Any?");
        }
    }

    // Try to get initial value from ConstantValue attribute or field
    if let Some(init_val) = init_val {
        let operator = if prop.flags.is_delegated() {
            " by "
        } else {
            " = "
        };
        out.push_str(operator);
        out.push_str(&init_val);
        out.push('\n');
        return; // Properties with initializers don't need custom getter shown
    }

    if prop.flags.is_delegated() {
        out.push_str("\n        get() = TODO(\"unrecovered property delegate\")\n");
        return;
    }

    // Try to render custom getter body
    if let Some(getter_body) = find_property_getter_body(cf, prop, 3, context) {
        // Only show custom getter if it's not a simple field access
        let trimmed = getter_body.trim();
        if !trimmed.is_empty() && !is_simple_field_getter(trimmed, &prop.name) {
            out.push('\n');
            out.push_str("        get() {\n");
            out.push_str(&getter_body);
            out.push_str("        }\n");
            return;
        }
    }

    if in_interface || prop.flags.modality() == Modality::Abstract || prop.flags.is_lateinit() {
        out.push('\n');
    } else if prop.receiver_type.is_some() {
        out.push_str("\n        get() = TODO(\"unrecovered property getter\")\n");
    } else {
        out.push_str(" = TODO(\"unrecovered property initializer\")\n");
    }
}

// ── Function rendering ────────────────────────────────────────────────────

fn render_function(
    out: &mut String,
    func: &KFunction,
    type_params: &[KTypeParameter],
    in_interface: bool,
    cf: &ClassFile,
    context: &KotlinGroupContext<'_>,
) {
    if let Some(context_types) = kotlin_context_receiver_types(cf, func) {
        if !context_types.is_empty() {
            out.push_str("    context(");
            out.push_str(
                &context_types
                    .iter()
                    .map(kotlin_type_name_from_java)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            out.push_str(")\n");
        }
    }
    out.push_str("    ");

    // Visibility
    let vis = func.flags.visibility();
    match vis {
        Visibility::Private => out.push_str("private "),
        Visibility::Protected => out.push_str("protected "),
        Visibility::Internal => out.push_str("internal "),
        _ => {}
    }

    // Modality (suppress abstract in interfaces — it's implicit)
    if !in_interface {
        match func.flags.modality() {
            Modality::Abstract => out.push_str("abstract "),
            Modality::Open => out.push_str("open "),
            Modality::Final => {} // default
            Modality::Sealed => {}
        }
    } else if func.flags.modality() == Modality::Open {
        out.push_str("open ");
    }

    // Modifiers
    if func.flags.is_inline() {
        out.push_str("inline ");
    }
    if func.flags.is_infix() {
        out.push_str("infix ");
    }
    if func.flags.is_operator() {
        out.push_str("operator ");
    }
    if func.flags.is_suspend() {
        out.push_str("suspend ");
    }
    if func.flags.is_tailrec() {
        out.push_str("tailrec ");
    }
    if func.flags.is_external() {
        out.push_str("external ");
    }

    out.push_str("fun ");

    // Function type parameters
    if !func.type_parameters.is_empty() {
        out.push_str(&render_type_params_decl(&func.type_parameters));
        out.push(' ');
    }

    // Extension receiver
    if let Some(ref recv) = func.receiver_type {
        let receiver = render_kotlin_type(recv, type_params);
        if receiver.contains(" -> ") {
            out.push_str(&format!("({receiver})"));
        } else {
            out.push_str(&receiver);
        }
        out.push('.');
    }

    // Name
    out.push_str(&kotlin_identifier(&func.name));

    // A damaged metadata string table can shift all parameter types. Use
    // the matched method descriptor only for an unambiguous parameter layout.
    let descriptor_types = func
        .value_parameters
        .iter()
        .any(|p| p.type_.as_ref().and_then(|t| t.class_name.as_deref()) == Some(""))
        .then(|| find_kotlin_function_member(cf, func, false))
        .flatten()
        .and_then(|m| MethodDescriptor::parse(&m.descriptor).ok())
        .filter(|d| {
            d.params.len() == func.value_parameters.len()
                && func.receiver_type.is_none()
                && !func.flags.is_suspend()
        });
    // Parameters — extract defaults from $default method
    let defaults = extract_function_default_values(cf, func, context);
    out.push('(');
    let params: Vec<String> = func
        .value_parameters
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let mut s = String::new();

            if p.flags.is_crossinline() {
                s.push_str("crossinline ");
            }
            if p.flags.is_noinline() {
                s.push_str("noinline ");
            }

            if p.vararg_element_type.is_some() {
                s.push_str("vararg ");
            }

            s.push_str(&kotlin_identifier(&p.name));
            s.push_str(": ");

            if let Some(ref vararg_ty) = p.vararg_element_type {
                s.push_str(&render_kotlin_type(vararg_ty, type_params));
            } else if let Some(ty) = descriptor_types.as_ref().and_then(|d| d.params.get(idx)) {
                s.push_str(&kotlin_type_name_from_java(ty));
                if !ty.is_primitive() && p.type_.as_ref().is_some_and(|t| t.nullable) {
                    s.push('?');
                }
            } else if let Some(ref ty) = p.type_ {
                s.push_str(&render_kotlin_type(ty, type_params));
            } else {
                s.push_str("Any?");
            }

            if p.flags.declares_default_value() {
                if let Some(val) = defaults.get(&idx) {
                    s.push_str(&format!(" = {}", normalize_default_value(val, p)));
                } else {
                    s.push_str(" = TODO(\"unrecovered default value\")");
                }
            }

            s
        })
        .collect();
    out.push_str(&params.join(", "));
    out.push(')');

    // Return type
    if let Some(ref ret) = func.return_type {
        let ret_str = render_kotlin_type(ret, type_params);
        if ret_str != "Unit" {
            out.push_str(": ");
            out.push_str(&ret_str);
        }
    }

    // Body placeholder (abstract functions don't have body)
    if func.flags.modality() == Modality::Abstract
        || in_interface && func.flags.modality() != Modality::Open
    {
        out.push('\n');
    } else {
        // Try to find and decompile the method body from bytecode
        let body = find_and_decompile(cf, func, context);
        if let Some(body_text) = body {
            if body_text.trim().is_empty() {
                out.push_str(" {}\n");
            } else {
                out.push_str(" {\n");
                out.push_str(&body_text);
                out.push_str("    }\n");
            }
        } else {
            out.push_str(" {}\n");
        }
    }
}

// ── File facade rendering ─────────────────────────────────────────────────

fn render_file_facade(
    out: &mut String,
    cf: &ClassFile,
    pkg: &KPackage,
    context: &KotlinGroupContext<'_>,
) {
    let tp: &[KTypeParameter] = &[];

    for prop in &pkg.properties {
        render_top_level_property(out, prop, tp, cf, context);
    }

    if !pkg.properties.is_empty() && !pkg.functions.is_empty() {
        out.push('\n');
    }

    for func in &pkg.functions {
        render_top_level_function(out, func, tp, cf, context);
    }
}

fn render_top_level_property(
    out: &mut String,
    prop: &KProperty,
    type_params: &[KTypeParameter],
    cf: &ClassFile,
    context: &KotlinGroupContext<'_>,
) {
    let init_val = get_field_initial_value(cf, None, prop, context);
    // Visibility
    let vis = prop.flags.visibility();
    match vis {
        Visibility::Private => out.push_str("private "),
        Visibility::Protected => out.push_str("protected "),
        Visibility::Internal => out.push_str("internal "),
        _ => {}
    }

    if prop.flags.is_const() && init_val.is_some() && !prop.flags.is_delegated() {
        out.push_str("const ");
    }
    if prop.flags.is_lateinit() {
        out.push_str("lateinit ");
    }

    if prop.flags.is_var() {
        out.push_str("var ");
    } else {
        out.push_str("val ");
    }

    if let Some(ref recv) = prop.receiver_type {
        let receiver = render_kotlin_type(recv, type_params);
        if receiver.contains(" -> ") {
            out.push_str(&format!("({receiver})"));
        } else {
            out.push_str(&receiver);
        }
        out.push('.');
    }

    out.push_str(&kotlin_identifier(&prop.name));
    out.push_str(": ");
    if let Some(ref ty) = prop.return_type {
        out.push_str(&render_kotlin_type(ty, type_params));
    } else {
        out.push_str("Any?");
    }
    if let Some(init_val) = init_val {
        let operator = if prop.flags.is_delegated() {
            " by "
        } else {
            " = "
        };
        out.push_str(operator);
        out.push_str(&init_val);
        out.push('\n');
    } else if prop.flags.is_delegated() {
        out.push_str("\n    get() = TODO(\"unrecovered property delegate\")\n");
    } else if prop.flags.is_lateinit() {
        out.push('\n');
    } else if let Some(getter_body) = find_property_getter_body(cf, prop, 2, context) {
        let trimmed = getter_body.trim();
        if !trimmed.is_empty() && !is_simple_field_getter(trimmed, &prop.name) {
            out.push_str("\n    get() {\n");
            out.push_str(&getter_body);
            out.push_str("    }\n");
        } else {
            out.push('\n');
        }
    } else if prop.receiver_type.is_some() {
        out.push_str("\n    get() = TODO(\"unrecovered property getter\")\n");
    } else {
        out.push_str(" = TODO(\"unrecovered property initializer\")\n");
    }
}

fn render_top_level_function(
    out: &mut String,
    func: &KFunction,
    type_params: &[KTypeParameter],
    cf: &ClassFile,
    context: &KotlinGroupContext<'_>,
) {
    if let Some(context_types) = kotlin_context_receiver_types(cf, func) {
        if !context_types.is_empty() {
            out.push_str("context(");
            out.push_str(
                &context_types
                    .iter()
                    .map(kotlin_type_name_from_java)
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            out.push_str(")\n");
        }
    }
    // Visibility
    let vis = func.flags.visibility();
    match vis {
        Visibility::Private => out.push_str("private "),
        Visibility::Protected => out.push_str("protected "),
        Visibility::Internal => out.push_str("internal "),
        _ => {}
    }

    // Modifiers
    if func.flags.is_inline() {
        out.push_str("inline ");
    }
    if func.flags.is_infix() {
        out.push_str("infix ");
    }
    if func.flags.is_operator() {
        out.push_str("operator ");
    }
    if func.flags.is_suspend() {
        out.push_str("suspend ");
    }
    if func.flags.is_tailrec() {
        out.push_str("tailrec ");
    }
    if func.flags.is_external() {
        out.push_str("external ");
    }

    out.push_str("fun ");

    if !func.type_parameters.is_empty() {
        out.push_str(&render_type_params_decl(&func.type_parameters));
        out.push(' ');
    }

    if let Some(ref recv) = func.receiver_type {
        let receiver = render_kotlin_type(recv, type_params);
        if receiver.contains(" -> ") {
            out.push_str(&format!("({receiver})"));
        } else {
            out.push_str(&receiver);
        }
        out.push('.');
    }

    out.push_str(&kotlin_identifier(&func.name));
    let defaults = extract_function_default_values(cf, func, context);
    out.push('(');
    let params: Vec<String> = func
        .value_parameters
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let mut s = String::new();
            if p.flags.is_crossinline() {
                s.push_str("crossinline ");
            }
            if p.flags.is_noinline() {
                s.push_str("noinline ");
            }
            if p.vararg_element_type.is_some() {
                s.push_str("vararg ");
            }
            s.push_str(&kotlin_identifier(&p.name));
            s.push_str(": ");
            if let Some(ref vararg_ty) = p.vararg_element_type {
                s.push_str(&render_kotlin_type(vararg_ty, type_params));
            } else if let Some(ref ty) = p.type_ {
                s.push_str(&render_kotlin_type(ty, type_params));
            } else {
                s.push_str("Any?");
            }
            if p.flags.declares_default_value() {
                if let Some(val) = defaults.get(&idx) {
                    s.push_str(&format!(" = {}", normalize_default_value(val, p)));
                } else {
                    s.push_str(" = TODO(\"unrecovered default value\")");
                }
            }
            s
        })
        .collect();
    out.push_str(&params.join(", "));
    out.push(')');

    if let Some(ref ret) = func.return_type {
        let ret_str = render_kotlin_type(ret, type_params);
        if ret_str != "Unit" {
            out.push_str(": ");
            out.push_str(&ret_str);
        }
    }

    // Top-level function body decompilation
    let body = find_and_decompile(cf, func, context);
    if let Some(body_text) = body {
        if body_text.trim().is_empty() {
            out.push_str(" {}\n");
        } else {
            out.push_str(" {\n");
            out.push_str(&body_text);
            out.push_str("}\n");
        }
    } else {
        out.push_str(" {}\n");
    }
}

// ── Body decompilation helper ─────────────────────────────────────────────

/// Find a method by name in the class file and decompile its body.
/// Returns None if no matching method with a body was found.
fn find_and_decompile(
    cf: &ClassFile,
    func: &KFunction,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    let method = find_kotlin_function_method(cf, func)?;
    let method = if func.flags.is_suspend() {
        method
            .code()
            .and_then(|code| {
                code.instructions.iter().find_map(|instruction| {
                    let InsnKind::Invoke { index, .. } = instruction.kind else {
                        return None;
                    };
                    let reference = match cf.constant_pool.get(index).ok()? {
                        CpEntry::Methodref(reference) | CpEntry::InterfaceMethodref(reference) => {
                            reference
                        }
                        _ => return None,
                    };
                    (reference.class_name.as_ref() == cf.this_class
                        && reference.name.as_ref() == format!("{}$suspendImpl", method.name))
                    .then(|| {
                        cf.methods.iter().find(|candidate| {
                            candidate.name == reference.name.as_ref()
                                && candidate.descriptor == reference.descriptor.as_ref()
                        })
                    })?
                })
            })
            .unwrap_or(method)
    } else {
        method
    };
    let descriptor = MethodDescriptor::parse(&method.descriptor).ok();
    let parameter_count = descriptor
        .as_ref()
        .map_or(func.value_parameters.len(), |descriptor| {
            descriptor.params.len()
        });
    let mut parameter_names = vec![String::new(); parameter_count];
    let represented_count = func.value_parameters.len()
        + usize::from(func.receiver_type.is_some())
        + usize::from(func.flags.is_suspend());
    let mut next = descriptor
        .as_ref()
        .map_or(0, |descriptor| descriptor.params.len())
        .saturating_sub(represented_count);
    let context_types = descriptor
        .as_ref()
        .map(|descriptor| descriptor.params.iter().take(next).collect::<Vec<_>>())
        .unwrap_or_default();
    for (index, name) in parameter_names.iter_mut().take(next).enumerate() {
        *name = context_types
            .get(index)
            .map(|ty| format!("this@{}", kotlin_type_label_from_java(ty)))
            .unwrap_or_else(|| format!("$context_receiver_{index}"));
    }
    if func.receiver_type.is_some() && next < parameter_names.len() {
        parameter_names[next] = "$kotlin$extension$this".into();
        next += 1;
    }
    for parameter in &func.value_parameters {
        if next >= parameter_names.len() {
            break;
        }
        parameter_names[next] = parameter.name.clone();
        next += 1;
    }
    let dispatch_receiver_label = (func.receiver_type.is_some() && !method.is_static())
        .then(|| kotlin_dispatch_receiver_label(&cf.this_class));
    crate::kotlin::body_writer::decompile_kotlin_body_in_group(
        method,
        cf,
        2,
        &parameter_names,
        dispatch_receiver_label.as_deref(),
        context,
    )
}

fn find_kotlin_function_method<'a>(
    cf: &'a ClassFile,
    func: &KFunction,
) -> Option<&'a crate::classfile::member::Method> {
    find_kotlin_function_member(cf, func, true)
}

fn find_kotlin_function_member<'a>(
    cf: &'a ClassFile,
    func: &KFunction,
    require_code: bool,
) -> Option<&'a crate::classfile::member::Method> {
    let signature = func.jvm_signature.as_ref();
    let expected_name = signature
        .and_then(|signature| signature.name.as_deref())
        .unwrap_or(&func.name);
    if let Some(descriptor) = signature.and_then(|signature| signature.descriptor.as_deref()) {
        return cf.methods.iter().find(|method| {
            method.name == expected_name
                && method.descriptor == descriptor
                && (!require_code || method.has_body())
        });
    }

    let expected_count = func.value_parameters.len()
        + usize::from(func.receiver_type.is_some())
        + usize::from(func.flags.is_suspend());
    cf.methods
        .iter()
        .filter(|method| method.name == expected_name && (!require_code || method.has_body()))
        .filter_map(|method| {
            let descriptor = MethodDescriptor::parse(&method.descriptor).ok()?;
            (descriptor.params.len() >= expected_count).then(|| {
                (
                    kotlin_function_match_score(func, &descriptor.params),
                    descriptor.params.len(),
                    method,
                )
            })
        })
        .max_by_key(|(score, parameter_count, _)| (*score, usize::MAX - *parameter_count))
        .map(|(_, _, method)| method)
        .or_else(|| {
            cf.methods
                .iter()
                .find(|method| method.name == expected_name && (!require_code || method.has_body()))
        })
}

fn kotlin_context_receiver_types(cf: &ClassFile, func: &KFunction) -> Option<Vec<JavaType>> {
    let method = find_kotlin_function_member(cf, func, false)?;
    let descriptor = MethodDescriptor::parse(&method.descriptor).ok()?;
    let represented_count = func.value_parameters.len()
        + usize::from(func.receiver_type.is_some())
        + usize::from(func.flags.is_suspend());
    let hidden_count = descriptor.params.len().saturating_sub(represented_count);
    Some(descriptor.params.into_iter().take(hidden_count).collect())
}

fn kotlin_type_label_from_java(ty: &JavaType) -> String {
    kotlin_type_name_from_java(ty)
        .trim_end_matches('?')
        .rsplit('.')
        .next()
        .unwrap_or("Context")
        .to_string()
}

fn kotlin_type_name_from_java(ty: &JavaType) -> String {
    if ty.array_dim > 0 {
        let mut element = ty.clone();
        element.array_dim -= 1;
        return format!("Array<{}>", kotlin_type_name_from_java(&element));
    }
    match ty.kind {
        TypeKind::Boolean => "Boolean".into(),
        TypeKind::Byte => "Byte".into(),
        TypeKind::Char => "Char".into(),
        TypeKind::Double => "Double".into(),
        TypeKind::Float => "Float".into(),
        TypeKind::Int | TypeKind::ByteChar | TypeKind::ShortChar => "Int".into(),
        TypeKind::Long => "Long".into(),
        TypeKind::Short => "Short".into(),
        TypeKind::Object | TypeKind::GenVar => ty
            .class_name
            .as_deref()
            .map(|name| name.rsplit('/').next().unwrap_or(name).replace('$', "."))
            .unwrap_or_else(|| "Any".into()),
        _ => "Any".into(),
    }
}

fn kotlin_function_match_score(func: &KFunction, params: &[JavaType]) -> usize {
    let mut expected = Vec::with_capacity(params.len());
    if let Some(receiver) = func.receiver_type.as_ref() {
        expected.push(Some(receiver));
    }
    expected.extend(
        func.value_parameters
            .iter()
            .map(|parameter| parameter.type_.as_ref()),
    );
    if func.flags.is_suspend() {
        expected.push(None);
    }

    if params.len() < expected.len() {
        return 0;
    }
    let params = &params[params.len() - expected.len()..];
    expected
        .into_iter()
        .zip(params)
        .map(|(expected, actual)| {
            expected.map_or(0, |expected| kotlin_type_match_score(expected, actual))
        })
        .sum()
}

fn kotlin_type_match_score(expected: &KType, actual: &JavaType) -> usize {
    if expected.type_parameter_id.is_some() || expected.type_parameter_name.is_some() {
        return usize::from(matches!(actual.kind, TypeKind::Object) || actual.array_dim > 0);
    }

    let Some(name) = expected.class_name.as_deref() else {
        return 0;
    };
    let primitive = match name {
        "kotlin/Boolean" if !expected.nullable => Some(TypeKind::Boolean),
        "kotlin/Byte" if !expected.nullable => Some(TypeKind::Byte),
        "kotlin/Char" if !expected.nullable => Some(TypeKind::Char),
        "kotlin/Double" if !expected.nullable => Some(TypeKind::Double),
        "kotlin/Float" if !expected.nullable => Some(TypeKind::Float),
        "kotlin/Int" if !expected.nullable => Some(TypeKind::Int),
        "kotlin/Long" if !expected.nullable => Some(TypeKind::Long),
        "kotlin/Short" if !expected.nullable => Some(TypeKind::Short),
        _ => None,
    };
    if let Some(kind) = primitive {
        return if actual.array_dim == 0 && actual.kind == kind {
            8
        } else {
            0
        };
    }

    if actual.array_dim > 0 {
        return usize::from(name == "kotlin/Array");
    }
    if actual.kind != TypeKind::Object {
        return 0;
    }
    let Some(actual_name) = actual.class_name.as_deref() else {
        return 1;
    };
    let expected_name = match name {
        "kotlin/Any" => "java/lang/Object",
        "kotlin/String" => "java/lang/String",
        "kotlin/CharSequence" => "java/lang/CharSequence",
        "kotlin/Throwable" => "java/lang/Throwable",
        "kotlin/Boolean" => "java/lang/Boolean",
        "kotlin/Byte" => "java/lang/Byte",
        "kotlin/Char" => "java/lang/Character",
        "kotlin/Double" => "java/lang/Double",
        "kotlin/Float" => "java/lang/Float",
        "kotlin/Int" => "java/lang/Integer",
        "kotlin/Long" => "java/lang/Long",
        "kotlin/Short" => "java/lang/Short",
        _ => name,
    };
    if actual_name == expected_name
        || name
            .strip_prefix("kotlin/Function")
            .is_some_and(|arity| actual_name == format!("kotlin/jvm/functions/Function{arity}"))
    {
        8
    } else {
        1
    }
}

/// Extract default parameter values by simulating each mask-controlled branch
/// of a `$default` method or synthetic default constructor.
fn extract_function_default_values(
    cf: &ClassFile,
    func: &KFunction,
    context: &KotlinGroupContext<'_>,
) -> HashMap<usize, String> {
    let jvm_name = func
        .jvm_signature
        .as_ref()
        .and_then(|signature| signature.name.as_deref())
        .unwrap_or(&func.name);
    let default_name = format!("{jvm_name}$default");
    let expected_descriptor = func
        .jvm_signature
        .as_ref()
        .and_then(|signature| signature.descriptor.as_deref());
    let original = find_kotlin_function_member(cf, func, false);
    let expected =
        expected_descriptor.and_then(|descriptor| MethodDescriptor::parse(descriptor).ok());

    cf.methods
        .iter()
        .filter(|method| {
            if method.name != default_name || method.code().is_none() {
                return false;
            }
            let Ok(candidate) = MethodDescriptor::parse(&method.descriptor) else {
                return false;
            };
            let Some(original) = original else {
                return expected.as_ref().is_none_or(|expected| {
                    candidate.params.len() >= expected.params.len()
                        && candidate.params[..expected.params.len()] == expected.params
                });
            };
            let Ok(original_descriptor) = MethodDescriptor::parse(&original.descriptor) else {
                return false;
            };
            let receiver_offset = usize::from(!original.is_static());
            candidate.params.len() > receiver_offset + original_descriptor.params.len()
                && candidate.params
                    [receiver_offset..receiver_offset + original_descriptor.params.len()]
                    == original_descriptor.params
        })
        .min_by_key(|method| {
            MethodDescriptor::parse(&method.descriptor)
                .map(|descriptor| descriptor.params.len())
                .unwrap_or(usize::MAX)
        })
        .map(|method| {
            let candidate = MethodDescriptor::parse(&method.descriptor).ok();
            let receiver_offset = original.is_some_and(|method| !method.is_static()) as usize;
            let represented_count = func.value_parameters.len()
                + usize::from(func.receiver_type.is_some())
                + usize::from(func.flags.is_suspend());
            let hidden_parameter_count = original
                .and_then(|method| MethodDescriptor::parse(&method.descriptor).ok())
                .map_or(0, |descriptor| {
                    descriptor.params.len().saturating_sub(represented_count)
                });
            let mut names = Vec::new();
            if receiver_offset != 0 {
                names.push("$this$default".into());
            }
            names.extend(
                (0..hidden_parameter_count).map(|index| format!("$context_receiver_{index}")),
            );
            if func.receiver_type.is_some() {
                names.push("$this$receiver".into());
            }
            names.extend(
                func.value_parameters
                    .iter()
                    .map(|parameter| parameter.name.clone()),
            );
            if func.flags.is_suspend() {
                names.push("$continuation".into());
            }
            names.resize(
                candidate.map_or(names.len(), |descriptor| descriptor.params.len()),
                "$synthetic".into(),
            );
            extract_mask_default_values(cf, method, &names, hidden_parameter_count, context)
        })
        .unwrap_or_default()
}

fn extract_constructor_default_values(
    cf: &ClassFile,
    constructor: &KConstructor,
    context: &KotlinGroupContext<'_>,
) -> HashMap<usize, String> {
    let expected = constructor
        .jvm_signature
        .as_ref()
        .and_then(|signature| signature.descriptor.as_deref())
        .and_then(|descriptor| MethodDescriptor::parse(descriptor).ok());

    let mask_count = constructor.value_parameters.len().div_ceil(32).max(1);
    cf.methods
        .iter()
        .filter(|method| {
            if method.name != "<init>" || method.code().is_none() {
                return false;
            }
            let Ok(candidate) = MethodDescriptor::parse(&method.descriptor) else {
                return false;
            };
            if candidate
                .params
                .last()
                .and_then(|ty| ty.class_name.as_deref())
                != Some("kotlin/jvm/internal/DefaultConstructorMarker")
            {
                return false;
            }
            if candidate.params.len() < constructor.value_parameters.len() + mask_count + 1 {
                return false;
            }
            let marker_index = candidate.params.len() - 1;
            candidate.params[marker_index - mask_count..marker_index]
                .iter()
                .all(|ty| *ty == JavaType::INT)
        })
        .min_by_key(|method| {
            let candidate = MethodDescriptor::parse(&method.descriptor).ok();
            let exact_prefix = expected.as_ref().is_some_and(|expected| {
                candidate.as_ref().is_some_and(|candidate| {
                    candidate.params.len() > expected.params.len()
                        && candidate.params[..expected.params.len()] == expected.params
                })
            });
            (
                !exact_prefix,
                candidate.map_or(usize::MAX, |candidate| candidate.params.len()),
            )
        })
        .map(|method| {
            let count = MethodDescriptor::parse(&method.descriptor)
                .map(|descriptor| descriptor.params.len())
                .unwrap_or(constructor.value_parameters.len());
            let mut names = constructor
                .value_parameters
                .iter()
                .map(|parameter| parameter.name.clone())
                .collect::<Vec<_>>();
            names.resize(count, "$synthetic".into());
            extract_mask_default_values(cf, method, &names, 0, context)
        })
        .unwrap_or_default()
}

fn extract_mask_default_values(
    cf: &ClassFile,
    method: &crate::classfile::member::Method,
    parameter_names: &[String],
    parameter_index_offset: usize,
    group: &KotlinGroupContext<'_>,
) -> HashMap<usize, String> {
    use crate::classfile::opcodes::opc;

    let Some(code) = method.code() else {
        return HashMap::new();
    };
    let mut defaults = HashMap::new();
    let lambda_bootstrap = group.lambda_bootstrap(cf);
    let context = RenderContext::for_method(
        code,
        cf,
        method.is_static(),
        &method.descriptor,
        parameter_names,
    )
    .with_shared_lambda_bootstrap(lambda_bootstrap);
    let instructions = &code.instructions;

    for index in 0..instructions.len().saturating_sub(3) {
        if instructions[index + 2].opcode != opc::iand
            || instructions[index + 3].opcode != opc::ifeq
        {
            continue;
        }
        let Some(bit) =
            instruction_int_constant(cf, &instructions[index + 1]).map(|value| value as u32)
        else {
            continue;
        };
        if bit == 0 || bit.count_ones() != 1 {
            continue;
        }
        let Some(target) = instructions[index + 3]
            .kind
            .branch_targets(
                instructions[index + 3].offset,
                instructions[index + 3].opcode,
            )
            .first()
            .copied()
        else {
            continue;
        };
        let Some(target_index) = instructions
            .iter()
            .position(|instruction| instruction.offset == target)
        else {
            continue;
        };
        if target_index <= index + 4 {
            continue;
        }
        let result = context.simulate(&instructions[index + 4..target_index], vec![]);
        let value = result.stmts.iter().rev().find_map(|stmt| match stmt {
            Expr::Assign { rhs, .. } => Some(kt_render_expr(rhs)),
            _ => None,
        });
        if let Some(value) = value.filter(|value| is_complete_kotlin_expression(value)) {
            let bit_index = bit.trailing_zeros() as usize;
            if let Some(parameter_index) = bit_index.checked_sub(parameter_index_offset) {
                defaults.insert(parameter_index, value);
            }
        }
    }
    defaults
}

fn instruction_int_constant(
    cf: &ClassFile,
    instruction: &crate::classfile::instruction::Instruction,
) -> Option<i32> {
    use crate::classfile::instruction::InsnKind;
    use crate::classfile::opcodes::opc;
    match instruction.opcode {
        opc::iconst_m1 => Some(-1),
        opc::iconst_0 => Some(0),
        opc::iconst_1 => Some(1),
        opc::iconst_2 => Some(2),
        opc::iconst_3 => Some(3),
        opc::iconst_4 => Some(4),
        opc::iconst_5 => Some(5),
        _ => match instruction.kind {
            InsnKind::BytePush { value } => Some(value as i32),
            InsnKind::ShortPush { value } => Some(value as i32),
            InsnKind::Ldc { index } => match cf.constant_pool.get(index).ok()? {
                CpEntry::Integer(value) => Some(*value),
                _ => None,
            },
            _ => None,
        },
    }
}

fn normalize_default_value(value: &str, parameter: &KValueParameter) -> String {
    if parameter
        .type_
        .as_ref()
        .and_then(|ty| ty.class_name.as_deref())
        == Some("kotlin/Boolean")
    {
        match value {
            "0" => return "false".into(),
            "1" => return "true".into(),
            _ => {}
        }
    }
    value.to_string()
}

/// Find a property getter method and decompile its body.
/// Kotlin generates getter names like: getPropertyName, isPropertyName, or just propertyName.
fn find_property_getter_body(
    cf: &ClassFile,
    prop: &KProperty,
    indent: usize,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    if let Some(signature) = prop
        .jvm_signature
        .as_ref()
        .and_then(|signature| signature.getter.as_ref())
    {
        let getter_names = property_getter_names(&prop.name);
        let method = cf.methods.iter().find(|method| {
            signature.name.as_deref().map_or_else(
                || getter_names.contains(&method.name),
                |name| method.name == name,
            ) && signature
                .descriptor
                .as_deref()
                .is_none_or(|descriptor| method.descriptor == descriptor)
                && method.code().is_some()
        })?;
        return decompile_property_accessor_body(method, cf, prop, indent, context);
    }
    let prop_name = &prop.name;
    // Try getter name patterns
    let getter_names = property_getter_names(prop_name);

    for getter_name in &getter_names {
        for m in &cf.methods {
            if m.name == *getter_name && m.code().is_some() && !m.is_static() {
                // Skip if this is a simple backing field getter (just returns this.field)
                let body = decompile_property_accessor_body(m, cf, prop, indent, context)?;
                return Some(body);
            }
        }
    }
    None
}

fn decompile_property_accessor_body(
    method: &crate::classfile::member::Method,
    cf: &ClassFile,
    prop: &KProperty,
    indent: usize,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    if prop.receiver_type.is_none() {
        return decompile_kotlin_body_in_group(method, cf, indent, &[], None, context);
    }

    let descriptor = MethodDescriptor::parse(&method.descriptor).ok()?;
    let mut parameter_names = vec![String::new(); descriptor.params.len()];
    if !parameter_names.is_empty() {
        parameter_names[0] = "$kotlin$extension$this".into();
    }
    let dispatch_receiver_label =
        (!method.is_static()).then(|| kotlin_dispatch_receiver_label(&cf.this_class));
    decompile_kotlin_body_in_group(
        method,
        cf,
        indent,
        &parameter_names,
        dispatch_receiver_label.as_deref(),
        context,
    )
}

fn property_getter_names(prop_name: &str) -> Vec<String> {
    let mut chars = prop_name.chars();
    let Some(first) = chars.next() else {
        return vec![String::new()];
    };
    let capitalized = format!("{}{}", first.to_uppercase(), chars.as_str());
    vec![
        format!("get{}", capitalized),
        format!("is{}", capitalized),
        prop_name.to_string(),
    ]
}

/// Check if a getter body is just a simple field access (return this.fieldName)
fn is_simple_field_getter(body: &str, prop_name: &str) -> bool {
    let trimmed = body.trim();
    let direct = format!("return this.{}", prop_name);
    let delegated = format!("return this.{}$delegate", prop_name);
    trimmed == direct
        || trimmed == format!("return {}", prop_name)
        || trimmed == delegated
        || trimmed
            .strip_prefix(&delegated)
            .is_some_and(|suffix| suffix.starts_with('.') || suffix.starts_with(" as "))
}

/// Get the initial value of a field from ConstantValue or its initializer method.
fn get_field_initial_value(
    cf: &ClassFile,
    backing: Option<&ClassFile>,
    prop: &KProperty,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    use crate::classfile::attribute::Attribute;
    let prop_name = prop
        .jvm_signature
        .as_ref()
        .and_then(|signature| signature.field.as_ref())
        .and_then(|signature| signature.name.as_deref())
        .unwrap_or(&prop.name);
    let prop_descriptor = prop
        .jvm_signature
        .as_ref()
        .and_then(|signature| signature.field.as_ref())
        .and_then(|signature| signature.descriptor.as_deref());
    let storage = backing
        .filter(|class| class.fields.iter().any(|field| field.name == prop_name))
        .unwrap_or(cf);
    let field = storage.fields.iter().find(|field| {
        field.name == prop_name
            && prop_descriptor.is_none_or(|descriptor| field.descriptor == descriptor)
    });
    let Some(field) = field else {
        // An optimizer can remove an inlined companion log tag. Require a
        // matching string literal used as a logging argument in the host.
        if prop.flags.is_const()
            && prop.name == "TAG"
            && prop_descriptor == Some("Ljava/lang/String;")
        {
            if let Some(value) = inlined_log_tag(backing.unwrap_or(cf)) {
                return Some(value);
            }
        }
        let computed = prop
            .flags
            .is_delegated()
            .then(|| recover_computed_delegate(storage, &prop.name, context))
            .flatten();
        return computed;
    };

    // First try ConstantValue attribute (for const val)
    for attr in &field.attributes {
        if let Attribute::ConstantValue(value) = attr {
            if let Ok(entry) = storage.constant_pool.get(value.constant_value_index) {
                return render_constant_value(entry, &field.descriptor);
            }
        }
    }

    let is_static_field = field.is_static();
    let init_method_name = if is_static_field {
        "<clinit>"
    } else {
        "<init>"
    };

    if let Some(value) = context.initializer_value(storage, prop_name) {
        return Some(value);
    }

    // Kotlin deliberately omits writes for explicit JVM-default initializers
    // such as `var count = 0` and `var value: T? = null`.  Only use that
    // default when the raw initializer bytecode contains no write to this
    // exact field.  If a write exists but expression recovery failed, keeping
    // the property unresolved is safer than silently replacing its value.
    if !prop.flags.is_lateinit()
        && !prop.flags.is_delegated()
        && !initializer_writes_field(
            storage,
            init_method_name,
            &storage.this_class,
            prop_name,
            &field.descriptor,
            is_static_field,
        )
    {
        return jvm_default_field_value(
            &field.descriptor,
            prop.return_type.as_ref().is_some_and(|ty| ty.nullable),
        );
    }

    None
}

fn inlined_log_tag(host: &ClassFile) -> Option<String> {
    let simple = host.this_class.rsplit('/').next()?;
    for ir in host.methods.iter().filter_map(|method| method.ir()) {
        let mut strings = HashMap::new();
        for block in &ir.blocks {
            for inst in &block.instructions {
                use crate::ir::IrInstruction;
                let expr = match inst {
                    IrInstruction::Assign { target, value } => {
                        strings.remove(&target.slot);
                        if let Expr::Const(ConstExpr {
                            value: ConstValue::StringRef(s),
                            ..
                        }) = value
                        {
                            strings.insert(target.slot, s);
                        }
                        value
                    }
                    IrInstruction::Effect(e) => e,
                    IrInstruction::Catch(_) | IrInstruction::UninitializedAllocation(_) => continue,
                };
                if let Expr::Invoke { owner, args, .. } = expr {
                    if !owner.ends_with("Log") {
                        continue;
                    }
                    let tag = match args.first() {
                        Some(Expr::Const(ConstExpr {
                            value: ConstValue::StringRef(s),
                            ..
                        })) => s,
                        Some(Expr::LocalVar(local)) => {
                            let Some(s) = strings.get(&local.slot) else {
                                continue;
                            };
                            *s
                        }
                        _ => continue,
                    };
                    if tag.as_ref() == simple {
                        return Some(crate::codegen::expr_writer::quoted_string(tag, true));
                    }
                }
            }
        }
    }
    None
}
fn recover_computed_delegate(
    cf: &ClassFile,
    prop_name: &str,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    let getter_name = property_getter_names(prop_name).into_iter().next()?;
    let delegate_name = format!("{getter_name}$delegate");
    let method = cf
        .methods
        .iter()
        .find(|method| method.name == delegate_name && method.code().is_some())?;
    let descriptor = MethodDescriptor::parse(&method.descriptor).ok()?;
    let parameter_names = descriptor
        .params
        .iter()
        .enumerate()
        .map(|(index, _)| {
            if index == 0 {
                "this".to_string()
            } else {
                format!("p{index}")
            }
        })
        .collect::<Vec<_>>();
    let body = decompile_kotlin_body_in_group(method, cf, 0, &parameter_names, None, context)?;
    let expression = body.trim().strip_prefix("return ")?;
    (!expression.is_empty()
        && !expression.contains('\n')
        && !expression.contains("TODO(")
        && !expression.contains("opaque")
        && !expression.contains("/*"))
    .then(|| expression.to_string())
}

fn initializer_writes_field(
    cf: &ClassFile,
    initializer_name: &str,
    owner: &str,
    field_name: &str,
    descriptor: &str,
    is_static: bool,
) -> bool {
    let expected_opcode = if is_static {
        opc::putstatic
    } else {
        opc::putfield
    };

    cf.methods
        .iter()
        .filter(|method| method.name == initializer_name)
        .filter_map(|method| method.code())
        .flat_map(|code| &code.instructions)
        .any(|instruction| {
            if instruction.opcode != expected_opcode {
                return false;
            }
            let InsnKind::Cp { index } = instruction.kind else {
                // A malformed/unrecognised field write must disable the
                // optimistic default-value fallback.
                return true;
            };
            match cf.constant_pool.get(index) {
                Ok(CpEntry::Fieldref(reference)) => {
                    reference.class_name.as_ref() == owner
                        && reference.name.as_ref() == field_name
                        && reference.descriptor.as_ref() == descriptor
                }
                Err(_) => true,
                _ => false,
            }
        })
}

fn jvm_default_field_value(descriptor: &str, nullable: bool) -> Option<String> {
    match descriptor {
        "Z" => Some("false".to_string()),
        "B" | "S" | "I" => Some("0".to_string()),
        "J" => Some("0L".to_string()),
        "F" => Some("0.0f".to_string()),
        "D" => Some("0.0".to_string()),
        "C" => Some("'\\u0000'".to_string()),
        descriptor if nullable && (descriptor.starts_with('L') || descriptor.starts_with('[')) => {
            Some("null".to_string())
        }
        _ => None,
    }
}

fn render_constant_value(
    entry: &crate::classfile::constant_pool::CpEntry,
    descriptor: &str,
) -> Option<String> {
    use crate::classfile::constant_pool::CpEntry;
    match entry {
        CpEntry::Integer(value) if descriptor == "Z" => Some((value != &0).to_string()),
        CpEntry::Integer(value) if descriptor == "C" => Some(
            crate::kotlin::body_writer::render_kotlin_char_literal(*value),
        ),
        CpEntry::Integer(value) => Some(value.to_string()),
        CpEntry::Long(value) => Some(format!("{}L", value)),
        CpEntry::Float(value) => Some(format!("{}f", value)),
        CpEntry::Double(value) => Some(value.to_string()),
        CpEntry::String(value) => Some(crate::codegen::expr_writer::quoted_string(value, true)),
        _ => None,
    }
}

fn recover_field_values(
    stmts: &[Expr],
    owner: &str,
    method_descriptor: &str,
    is_static: bool,
    context: &KotlinGroupContext<'_>,
) -> HashMap<String, String> {
    let mut locals = HashMap::<u16, Expr>::new();
    let mut recovered = HashMap::new();

    for stmt in stmts {
        match stmt {
            Expr::Assign { lhs, rhs } => {
                if let Expr::LocalVar(local) = lhs.as_ref() {
                    let mut value = rhs.as_ref().clone();
                    substitute_initializer_locals(&mut value, &locals);
                    locals.insert(local.slot, value);
                }
            }
            Expr::ArrayStore {
                array,
                index,
                value,
            } => {
                let Expr::LocalVar(local) = array.as_ref() else {
                    continue;
                };
                let mut value = value.as_ref().clone();
                substitute_initializer_locals(&mut value, &locals);
                let Some(target) = locals.get_mut(&local.slot) else {
                    continue;
                };
                let Expr::NewArray { initializer, .. } = target else {
                    continue;
                };
                let Some(index) = initializer_index(index) else {
                    continue;
                };
                let values = initializer.get_or_insert_with(Vec::new);
                while values.len() <= index {
                    values.push(Expr::Const(ConstExpr {
                        value: ConstValue::Null,
                        ty: crate::types::java_type::JavaType::UNKNOWN,
                    }));
                }
                values[index] = value;
            }
            Expr::Field {
                dir: FieldDir::Put,
                owner: target_owner,
                name,
                value: Some(value),
                ..
            } if target_owner == owner => {
                // A later use of a stored reference should read the property,
                // not evaluate its constructor or factory call a second time.
                let stored = if let Expr::LocalVar(local) = value.as_ref() {
                    Some(local.slot)
                } else {
                    None
                };
                let mut value = value.as_ref().clone();
                substitute_initializer_locals(&mut value, &locals);
                if let Some(slot) = stored.filter(|s| locals.contains_key(s)) {
                    if matches!(
                        &value,
                        Expr::Invoke { .. } | Expr::New { .. } | Expr::NewArray { .. }
                    ) {
                        if let Some(prop) = context
                            .metadata(owner)
                            .and_then(|m| m.class.as_ref())
                            .and_then(|cls| {
                                cls.properties.iter().find(|p| {
                                    !p.flags.is_var()
                                        && !p.flags.is_delegated()
                                        && p.jvm_signature
                                            .as_ref()
                                            .and_then(|s| s.field.as_ref())
                                            .and_then(|f| f.name.as_deref())
                                            .unwrap_or(&p.name)
                                            == name
                                })
                            })
                        {
                            locals.insert(slot, Expr::Name(kotlin_identifier(&prop.name)));
                        }
                    }
                }
                recovered.insert(name.clone(), value);
            }
            _ => {}
        }
    }

    let allowed_locals = initializer_parameter_slots(method_descriptor, is_static);
    recovered
        .into_iter()
        .filter_map(|(name, mut value)| {
            replace_suspend_lambda_constructors(&mut value, context);
            if !initializer_expr_is_safe(&value, &allowed_locals) {
                return None;
            }
            crate::kotlin::body_writer::resolve_kotlin_expression(&mut value, owner, context);
            let rendered = kt_render_expr(&value);
            is_complete_kotlin_expression(&rendered).then_some((name, rendered))
        })
        .collect()
}

fn recover_run_catching_class_probe(
    cf: &ClassFile,
    method: &crate::classfile::member::Method,
    field_name: &str,
) -> Option<String> {
    let code = method.code()?;
    if !code
        .exception_table
        .iter()
        .any(|handler| handler.catch_type.as_deref() == Some("java/lang/Throwable"))
    {
        return None;
    }

    let mut has_result_constructor = false;
    let mut has_result_failure_test = false;
    let mut has_create_failure = false;
    let mut class_name = None;
    let mut booleans = Vec::new();

    for (index, instruction) in code.instructions.iter().enumerate() {
        let InsnKind::Invoke {
            index: cp_index, ..
        } = instruction.kind
        else {
            continue;
        };
        let reference = match cf.constant_pool.get(cp_index).ok()? {
            CpEntry::Methodref(reference) | CpEntry::InterfaceMethodref(reference) => reference,
            _ => continue,
        };
        match (reference.class_name.as_ref(), reference.name.as_ref()) {
            ("kotlin/Result", "constructor-impl") => has_result_constructor = true,
            ("kotlin/Result", "isFailure-impl") => has_result_failure_test = true,
            ("kotlin/ResultKt", "createFailure") => has_create_failure = true,
            ("java/lang/Class", "forName") => {
                let previous = code.instructions.get(index.checked_sub(1)?)?;
                let InsnKind::Ldc { index } = previous.kind else {
                    continue;
                };
                if let Ok(CpEntry::String(value)) = cf.constant_pool.get(index) {
                    class_name = Some(value.clone());
                }
            }
            ("java/lang/Boolean", "valueOf") => {
                let previous = code.instructions.get(index.checked_sub(1)?)?;
                if let Some(value) = instruction_int_constant(cf, previous) {
                    booleans.push(value != 0);
                }
            }
            _ => {}
        }
    }

    let writes_target = code.instructions.iter().any(|instruction| {
        let InsnKind::Cp { index } = instruction.kind else {
            return false;
        };
        matches!(
            cf.constant_pool.get(index),
            Ok(CpEntry::Fieldref(reference))
                if reference.class_name.as_ref() == cf.this_class && reference.name.as_ref() == field_name
        )
    });
    let [success, fallback] = booleans.as_slice() else {
        return None;
    };
    if !writes_target || !has_result_constructor || !has_result_failure_test || !has_create_failure
    {
        return None;
    }

    Some(format!(
        "runCatching {{ Class.forName(\"{}\"); {} }}.getOrDefault({})",
        class_name?.escape_default(),
        success,
        fallback
    ))
}

fn is_complete_kotlin_expression(rendered: &str) -> bool {
    !rendered.is_empty() && !rendered.contains("opaque") && !rendered.contains("/*")
}

fn initializer_index(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Const(ConstExpr {
            value: ConstValue::Int(value),
            ..
        }) if *value >= 0 => Some(*value as usize),
        _ => None,
    }
}

fn initializer_parameter_slots(descriptor: &str, is_static: bool) -> HashSet<u16> {
    let mut slots = HashSet::new();
    if !is_static {
        slots.insert(0);
    }
    let Ok(descriptor) = MethodDescriptor::parse(descriptor) else {
        return slots;
    };
    let mut slot = if is_static { 0 } else { 1 };
    for ty in descriptor.params {
        slots.insert(slot);
        slot += if ty.is_wide() { 2 } else { 1 };
    }
    slots
}

fn replace_suspend_lambda_constructors(expr: &mut Expr, context: &KotlinGroupContext<'_>) {
    if let Expr::New { args, .. } = expr {
        for arg in args {
            replace_suspend_lambda_constructors(arg, context);
        }
    }

    if let Expr::New {
        class_name,
        args,
        descriptor,
    } = expr
    {
        if class_name.contains("$$inlined$computedOn") {
            if let Some(body) = decompile_computed_on_delegate(class_name, context) {
                if args.len() == 3 {
                    *expr = Expr::InvokeDynamic {
                        name: "computedOn".into(),
                        descriptor: "()Lkotlin/properties/ReadWriteProperty;".into(),
                        bootstrap_index: u16::MAX,
                        args: args.clone(),
                        concat_recipe: None,
                        lambda_body: Some(LambdaBootstrap::KotlinLambda {
                            body: body.into(),
                            capture_count: 3,
                        }),
                    };
                    return;
                }
            }
        }

        if let Some(class) = context.get(class_name) {
            if class.super_class.as_deref() == Some("kotlin/coroutines/jvm/internal/SuspendLambda")
            {
                if let Some((body, capture_count)) = decompile_kotlin_suspend_lambda(class, context)
                {
                    let captures = MethodDescriptor::parse(descriptor)
                        .ok()
                        .map(|constructor| {
                            args.iter()
                                .zip(constructor.params.iter())
                                .filter(|(_, ty)| {
                                    ty.class_name.as_deref()
                                        != Some("kotlin/coroutines/Continuation")
                                })
                                .map(|(arg, _)| arg.clone())
                                .take(capture_count)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if captures.len() != capture_count {
                        return;
                    }
                    *expr = Expr::InvokeDynamic {
                        name: "suspendLambda".into(),
                        descriptor: "()Lkotlin/jvm/functions/Function3;".into(),
                        bootstrap_index: u16::MAX,
                        args: captures,
                        concat_recipe: None,
                        lambda_body: Some(LambdaBootstrap::KotlinLambda {
                            body: body.into(),
                            capture_count,
                        }),
                    };
                    return;
                }
            }
            if let Some((body, capture_count)) = decompile_kotlin_function_object(class) {
                let captures = args.clone();
                *expr = Expr::InvokeDynamic {
                    name: "kotlinFunctionObject".into(),
                    descriptor: "()Lkotlin/jvm/functions/Function;".into(),
                    bootstrap_index: u16::MAX,
                    args: captures,
                    concat_recipe: None,
                    lambda_body: Some(LambdaBootstrap::KotlinLambda {
                        body: body.into(),
                        capture_count,
                    }),
                };
                return;
            }
            if let Some(object) =
                recover_anonymous_constructor(class_name, descriptor, args, context)
            {
                *expr = object;
                return;
            }
        }
    }

    match expr {
        Expr::BinOp(_, left, right)
        | Expr::Coalesce {
            value: left,
            fallback: right,
        } => {
            replace_suspend_lambda_constructors(left, context);
            replace_suspend_lambda_constructors(right, context);
        }
        Expr::UnOp(_, value)
        | Expr::Cast(_, _, value)
        | Expr::InstanceOf(value, _)
        | Expr::ArrayLength(value)
        | Expr::Throw(value) => replace_suspend_lambda_constructors(value, context),
        Expr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            if let crate::ir::TernaryCondition::Expression(cond) = cond {
                replace_suspend_lambda_constructors(cond, context);
            }
            replace_suspend_lambda_constructors(then_expr, context);
            replace_suspend_lambda_constructors(else_expr, context);
        }
        Expr::SwitchExpression { selector, arms } => {
            replace_suspend_lambda_constructors(selector, context);
            for (_, value) in arms {
                replace_suspend_lambda_constructors(value, context);
            }
        }
        Expr::Field { object, value, .. } => {
            if let Some(object) = object {
                replace_suspend_lambda_constructors(object, context);
            }
            if let Some(value) = value {
                replace_suspend_lambda_constructors(value, context);
            }
        }
        Expr::Invoke { object, args, .. } => {
            if let Some(object) = object {
                replace_suspend_lambda_constructors(object, context);
            }
            for arg in args {
                replace_suspend_lambda_constructors(arg, context);
            }
        }
        Expr::InvokeDynamic { args, .. } => {
            for arg in args {
                replace_suspend_lambda_constructors(arg, context);
            }
        }
        Expr::New { .. } => {}
        Expr::ArrayLoad { array, index, .. } => {
            replace_suspend_lambda_constructors(array, context);
            replace_suspend_lambda_constructors(index, context);
        }
        Expr::ArrayStore {
            array,
            index,
            value,
        } => {
            replace_suspend_lambda_constructors(array, context);
            replace_suspend_lambda_constructors(index, context);
            replace_suspend_lambda_constructors(value, context);
        }
        Expr::NewArray {
            dimensions,
            initializer,
            ..
        } => {
            for dimension in dimensions {
                replace_suspend_lambda_constructors(dimension, context);
            }
            if let Some(values) = initializer {
                for value in values {
                    replace_suspend_lambda_constructors(value, context);
                }
            }
        }
        Expr::Assign { lhs, rhs } => {
            replace_suspend_lambda_constructors(lhs, context);
            replace_suspend_lambda_constructors(rhs, context);
        }
        Expr::Monitor { object, .. } => replace_suspend_lambda_constructors(object, context),
        Expr::Return(Some(value)) => replace_suspend_lambda_constructors(value, context),
        Expr::Const(_)
        | Expr::LocalVar(_)
        | Expr::Null
        | Expr::This(_)
        | Expr::Name(_)
        | Expr::IInc { .. }
        | Expr::Return(None)
        | Expr::Opaque { .. } => {}
    }
}

fn kotlin_type_is_anonymous(ty: &KType) -> bool {
    ty.class_name
        .as_deref()
        .and_then(|name| name.rsplit('$').next())
        .is_some_and(|suffix| !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit()))
}

fn label_anonymous_outer_this(expr: Expr) -> Expr {
    match expr {
        Expr::This(owner) => Expr::LocalVar(crate::ir::LocalVarExpr {
            slot: 0,
            ty: JavaType::object(&owner),
            name: Some(format!(
                "this@{}",
                owner.rsplit(['/', '$']).next().unwrap_or(&owner)
            )),
        }),
        Expr::LocalVar(mut local)
            if local.slot == 0 && local.name.as_deref().is_some_and(|name| name == "this") =>
        {
            if let Some(owner) = local.ty.class_name.as_deref() {
                local.name = Some(format!(
                    "this@{}",
                    owner.rsplit(['/', '$']).next().unwrap_or(owner)
                ));
            }
            Expr::LocalVar(local)
        }
        other => other,
    }
}

fn decompile_kotlin_anonymous_object(
    class: &ClassFile,
    constructor_descriptor: &str,
    context: &KotlinGroupContext<'_>,
) -> Option<(String, usize)> {
    let suffix = class.this_class.rsplit('$').next()?;
    if suffix.is_empty() || !suffix.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let metadata = context.metadata(&class.this_class)?;
    if metadata.kind != MetadataKind::Class {
        return None;
    }
    let cls = metadata.class.as_ref()?;
    let constructor = class.methods.iter().find(|method| {
        method.name == "<init>"
            && method.descriptor == constructor_descriptor
            && method.code().is_some()
    })?;
    let descriptor = MethodDescriptor::parse(constructor_descriptor).ok()?;
    let capture_count = descriptor.params.len();
    let parameter_names = (0..capture_count)
        .map(|index| format!("$kotlin$capture${index}"))
        .collect::<Vec<_>>();
    let super_arguments = recover_anonymous_super_arguments(class, constructor, &parameter_names)?;

    let mut supertypes = cls
        .supertypes
        .iter()
        .filter(|ty| ty.class_name.as_deref() != Some("kotlin/Any"))
        .map(|ty| render_kotlin_type(ty, &cls.type_parameters))
        .collect::<Vec<_>>();
    if class.super_class.as_deref() != Some("java/lang/Object") {
        let supertype = supertypes.first_mut()?;
        supertype.push('(');
        supertype.push_str(&super_arguments);
        supertype.push(')');
    }

    let mut body = String::new();
    render_class_body(&mut body, class, cls, None, context);
    for (index, field) in class
        .fields
        .iter()
        .filter(|field| !field.is_static() && field.is_synthetic())
        .enumerate()
    {
        body = body.replace(
            &format!("this.{}", kotlin_identifier(&field.name)),
            &format!("__abyss_capture_{index}"),
        );
    }
    if body.contains("opaque") || body.contains("TODO(") || body.contains("/*") {
        return None;
    }
    body = body
        .lines()
        .map(|line| {
            let line = line
                .replacen("    open val ", "    override val ", 1)
                .replacen("    open var ", "    override var ", 1)
                .replacen("    open fun ", "    override fun ", 1)
                .replacen("    open operator fun ", "    override operator fun ", 1);
            format!("    {line}")
        })
        .collect::<Vec<_>>()
        .join("\n");

    let header = if supertypes.is_empty() {
        "object".to_string()
    } else {
        format!("object : {}", supertypes.join(", "))
    };
    let source = if body.trim().is_empty() {
        format!("{header} {{}}")
    } else {
        format!("{header} {{\n{body}\n    }}")
    };
    Some((source, capture_count))
}

pub(crate) fn recover_anonymous_constructor(
    class_name: &str,
    descriptor: &str,
    args: &[Expr],
    context: &KotlinGroupContext<'_>,
) -> Option<Expr> {
    let class = context.get(class_name)?;
    let (body, capture_count) = decompile_kotlin_anonymous_object(class, descriptor, context)?;
    Some(Expr::InvokeDynamic {
        name: "anonymousObject".into(),
        descriptor: descriptor.to_owned(),
        bootstrap_index: u16::MAX,
        args: args
            .iter()
            .cloned()
            .map(label_anonymous_outer_this)
            .collect(),
        concat_recipe: None,
        lambda_body: Some(LambdaBootstrap::KotlinLambda {
            body: body.into(),
            capture_count,
        }),
    })
}

fn recover_anonymous_super_arguments(
    class: &ClassFile,
    constructor: &crate::classfile::member::Method,
    parameter_names: &[String],
) -> Option<String> {
    if class.super_class.as_deref() == Some("java/lang/Object") {
        return Some(String::new());
    }
    let code = constructor.code()?;
    let super_name = class.super_class.as_deref()?;
    let super_index = code.instructions.iter().position(|instruction| {
        let InsnKind::Invoke { index, .. } = instruction.kind else {
            return false;
        };
        matches!(
            class.constant_pool.get(index),
            Ok(CpEntry::Methodref(reference))
                if reference.class_name.as_ref() == super_name && reference.name.as_ref() == "<init>"
        )
    })?;
    let context =
        RenderContext::for_method(code, class, false, &constructor.descriptor, parameter_names);
    let result = context.simulate(&code.instructions[..=super_index], vec![]);
    let (args, descriptor) = result.stmts.iter().find_map(|statement| match statement {
        Expr::Invoke {
            name,
            args,
            descriptor,
            ..
        } if name == "super" => Some((args.as_slice(), descriptor.as_str())),
        _ => None,
    })?;
    let args = source_constructor_arguments(args, descriptor);
    let parameter_types = MethodDescriptor::parse(descriptor).ok()?.params;
    Some(
        args.iter()
            .enumerate()
            .map(|(index, arg)| {
                if parameter_types.get(index) == Some(&JavaType::BOOLEAN) {
                    if let Expr::Const(ConstExpr {
                        value: ConstValue::Int(value),
                        ..
                    }) = arg
                    {
                        return (*value != 0).to_string();
                    }
                }
                kt_render_expr(arg)
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn source_constructor_arguments<'a>(args: &'a [Expr], descriptor: &str) -> Vec<&'a Expr> {
    let Ok(descriptor) = MethodDescriptor::parse(descriptor) else {
        return args.iter().collect();
    };
    let marker_index = descriptor.params.len().checked_sub(1);
    if marker_index
        .and_then(|index| descriptor.params.get(index))
        .and_then(|ty| ty.class_name.as_deref())
        != Some("kotlin/jvm/internal/DefaultConstructorMarker")
    {
        return args.iter().collect();
    }
    let marker_index = marker_index.unwrap_or_default();
    if marker_index == 0 {
        return Vec::new();
    }
    let Some(mask) = marker_index
        .checked_sub(1)
        .and_then(|index| args.get(index))
        .and_then(|arg| match arg {
            Expr::Const(ConstExpr {
                value: ConstValue::Int(value),
                ..
            }) => Some(*value as u32),
            _ => None,
        })
    else {
        return args.iter().collect();
    };
    let source_count = marker_index.saturating_sub(1);
    let last_required = (0..source_count)
        .rev()
        .find(|index| mask & (1u32 << index) == 0);
    last_required.map_or_else(Vec::new, |last| args[..=last].iter().collect())
}

fn decompile_computed_on_delegate(
    class_name: &str,
    context: &KotlinGroupContext<'_>,
) -> Option<String> {
    let consumer_name = format!("{class_name}$1");
    let consumer = context.get(&consumer_name)?;
    let method = consumer.methods.iter().find(|method| {
        method.name == "accept"
            && !method.is_bridge()
            && !method.is_synthetic()
            && method.code().is_some()
    })?;
    let code = method.code()?;
    let current_name = crate::codegen::stmt_writer::lvt_entries(code)
        .into_iter()
        .filter(|entry| entry.slot == 2 && !entry.name.starts_with('$'))
        .min_by_key(|entry| entry.start_pc)
        .map(|entry| kotlin_identifier(&entry.name))
        .unwrap_or_else(|| "current".into());
    let body =
        decompile_kotlin_body_in_group(method, consumer, 0, &["event".into()], None, context)?;
    let setter = "access$setValue$p`(";
    let mut lines = Vec::new();
    let mut returned = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.contains("access$getValue$p`(")
            || (trimmed.starts_with("val ") && trimmed.contains("this.`this$0`"))
        {
            continue;
        }
        if trimmed.contains(setter) {
            let open = trimmed.find('(')?;
            let close = trimmed.rfind(')')?;
            let arguments = split_top_level_arguments(&trimmed[open + 1..close]);
            let value = arguments.get(1)?.trim();
            lines.push(format!("return@__abyss_computed {value}"));
            returned = true;
            continue;
        }
        lines.push(line.to_string());
    }
    if !returned {
        return None;
    }
    let accumulator = format!(
        "__abyss_computed@ {{ event, {current_name} ->\n{}\n}}",
        lines
            .iter()
            .map(|line| format!("    {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    Some(format!(
        "EventListenerKt.computedOn(__abyss_capture_1 as EventListener, __abyss_capture_0, (__abyss_capture_2).toShort(), {accumulator})"
    ))
}

// Values in this map have already been expanded at their definition. A
// second walk through the copied tree would apply later writes retroactively
// and exponentially replicate branches that read a shared temporary.
fn substitute_initializer_locals(expr: &mut Expr, locals: &HashMap<u16, Expr>) {
    let mut remaining = 1024usize;
    expr.visit_mut(&mut |node| {
        let Expr::LocalVar(local) = node else {
            return;
        };
        let Some(value) = locals.get(&local.slot) else {
            return;
        };
        let mut cost = 0;
        value.visit(&mut |_| cost += 1);
        if let Some(left) = remaining.checked_sub(cost) {
            remaining = left;
            *node = value.clone();
        }
    });
}
fn initializer_expr_is_safe(expr: &Expr, allowed_locals: &HashSet<u16>) -> bool {
    match expr {
        Expr::Opaque { .. }
        | Expr::Assign { .. }
        | Expr::IInc { .. }
        | Expr::Monitor { .. }
        | Expr::Throw(_)
        | Expr::Return(_)
        | Expr::ArrayStore { .. }
        | Expr::Field {
            dir: FieldDir::Put, ..
        } => false,
        Expr::LocalVar(local) => allowed_locals.contains(&local.slot) && local.name.is_some(),
        Expr::Const(_) | Expr::Null | Expr::This(_) | Expr::Name(_) => true,
        Expr::BinOp(_, left, right)
        | Expr::Coalesce {
            value: left,
            fallback: right,
        } => {
            initializer_expr_is_safe(left, allowed_locals)
                && initializer_expr_is_safe(right, allowed_locals)
        }
        Expr::UnOp(_, value)
        | Expr::Cast(_, _, value)
        | Expr::InstanceOf(value, _)
        | Expr::ArrayLength(value) => initializer_expr_is_safe(value, allowed_locals),
        Expr::Ternary {
            cond,
            then_expr,
            else_expr,
        } => {
            (match cond {
                crate::ir::TernaryCondition::Rendered(_) => true,
                crate::ir::TernaryCondition::Expression(cond) => {
                    initializer_expr_is_safe(cond, allowed_locals)
                }
            }) && initializer_expr_is_safe(then_expr, allowed_locals)
                && initializer_expr_is_safe(else_expr, allowed_locals)
        }
        Expr::SwitchExpression { selector, arms } => {
            initializer_expr_is_safe(selector, allowed_locals)
                && arms
                    .iter()
                    .all(|(_, value)| initializer_expr_is_safe(value, allowed_locals))
        }
        Expr::Field { object, value, .. } => {
            object
                .as_deref()
                .is_none_or(|value| initializer_expr_is_safe(value, allowed_locals))
                && value
                    .as_deref()
                    .is_none_or(|value| initializer_expr_is_safe(value, allowed_locals))
        }
        Expr::Invoke { object, args, .. } => {
            object
                .as_deref()
                .is_none_or(|value| initializer_expr_is_safe(value, allowed_locals))
                && args
                    .iter()
                    .all(|value| initializer_expr_is_safe(value, allowed_locals))
        }
        Expr::InvokeDynamic {
            name,
            args,
            lambda_body,
            ..
        } => {
            (lambda_body.is_some() || name == "makeConcat" || name == "makeConcatWithConstants")
                && args
                    .iter()
                    .all(|value| initializer_expr_is_safe(value, allowed_locals))
        }
        Expr::ArrayLoad { array, index, .. } => {
            initializer_expr_is_safe(array, allowed_locals)
                && initializer_expr_is_safe(index, allowed_locals)
        }
        Expr::NewArray {
            dimensions,
            initializer,
            ..
        } => {
            dimensions
                .iter()
                .all(|value| initializer_expr_is_safe(value, allowed_locals))
                && initializer.as_ref().is_none_or(|values| {
                    values
                        .iter()
                        .all(|value| initializer_expr_is_safe(value, allowed_locals))
                })
        }
        Expr::New {
            class_name, args, ..
        } => {
            (source_named_class(class_name)
                || (class_name.contains('$')
                    && class_name.rsplit('/').next().is_some_and(|n| {
                        n.chars()
                            .all(|c| c.is_alphanumeric() || matches!(c, '$' | '_'))
                    })))
                && args
                    .iter()
                    .all(|value| initializer_expr_is_safe(value, allowed_locals))
        }
    }
}

fn source_named_class(class_name: &str) -> bool {
    class_name.split('$').skip(1).all(|segment| {
        segment
            .chars()
            .next()
            .is_some_and(|first| first == '_' || first.is_alphabetic())
    })
}

// ── Annotation rendering ──────────────────────────────────────────────────

fn render_class_annotations(out: &mut String, cf: &ClassFile) {
    for attr in &cf.attributes {
        if let Attribute::RuntimeVisibleAnnotations(anns) = attr {
            for ann in anns {
                // Skip kotlin internal annotations
                if ann.type_descriptor.starts_with("Lkotlin/")
                    || ann
                        .type_descriptor
                        .starts_with("Lorg/jetbrains/annotations/")
                {
                    continue;
                }
                let name = ann
                    .type_descriptor
                    .trim_start_matches('L')
                    .trim_end_matches(';')
                    .rsplit('/')
                    .next()
                    .unwrap_or(&ann.type_descriptor);
                out.push_str(&format!("@{}\n", name));
            }
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────

fn extract_package(class_name: &str) -> Option<String> {
    let last_slash = class_name.rfind('/')?;
    Some(class_name[..last_slash].to_string())
}

fn kotlin_dispatch_receiver_label(class_name: &str) -> String {
    class_name
        .rsplit(['/', '$'])
        .next()
        .unwrap_or(class_name)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{
        is_complete_kotlin_expression, is_simple_field_getter, kotlin_dispatch_receiver_label,
        kotlin_type_is_anonymous, kotlin_type_match_score, label_anonymous_outer_this,
        merge_enum_entry_declaration, source_constructor_arguments, source_named_class,
    };
    use crate::ir::{ConstExpr, ConstValue, Expr, LocalVarExpr};
    use crate::kotlin::metadata::{KFlags, KType};
    use crate::types::JavaType;

    fn class_type(name: &str) -> KType {
        KType {
            flags: KFlags(0),
            nullable: false,
            class_name: Some(name.into()),
            type_parameter_id: None,
            type_parameter_name: None,
            arguments: Vec::new(),
            outer_type: None,
            abbreviated_type: None,
        }
    }

    #[test]
    fn dispatch_receiver_label_uses_innermost_declaration_name() {
        assert_eq!(kotlin_dispatch_receiver_label("pkg/Outer$Inner"), "Inner");
        assert_eq!(kotlin_dispatch_receiver_label("pkg/TopLevel"), "TopLevel");
    }

    #[test]
    fn metadata_type_matching_distinguishes_overload_receivers_and_primitives() {
        let block_pos = class_type("net/minecraft/core/BlockPos");
        assert!(
            kotlin_type_match_score(&block_pos, &JavaType::object("net/minecraft/core/BlockPos"))
                > kotlin_type_match_score(
                    &block_pos,
                    &JavaType::object("net/minecraft/world/phys/Vec3")
                )
        );

        let int_type = class_type("kotlin/Int");
        assert!(
            kotlin_type_match_score(&int_type, &JavaType::INT)
                > kotlin_type_match_score(&int_type, &JavaType::DOUBLE)
        );
    }

    #[test]
    fn named_nested_classes_are_safe_initializer_types() {
        assert!(source_named_class("pkg/Outer$Named"));
        assert!(source_named_class("pkg/Outer$Named$Nested"));
        assert!(!source_named_class("pkg/Outer$1"));
        assert!(!source_named_class("pkg/Outer$$inlined"));
    }

    #[test]
    fn anonymous_object_type_and_outer_this_are_source_level() {
        let anonymous = class_type("pkg/Outer$value$1");
        assert!(kotlin_type_is_anonymous(&anonymous));

        let labeled = label_anonymous_outer_this(Expr::LocalVar(LocalVarExpr {
            slot: 0,
            ty: JavaType::object("pkg/Outer$Nested"),
            name: Some("this".into()),
        }));
        assert!(matches!(
            labeled,
            Expr::LocalVar(LocalVarExpr { name: Some(name), .. }) if name == "this@Nested"
        ));
    }

    #[test]
    fn anonymous_super_call_drops_trailing_defaulted_arguments() {
        let int = |value| {
            Expr::Const(ConstExpr {
                value: ConstValue::Int(value),
                ty: JavaType::INT,
            })
        };
        let args = vec![int(1), int(2), Expr::Null, int(4), Expr::Null];
        let visible = source_constructor_arguments(
            &args,
            "(IZLjava/util/List;ILkotlin/jvm/internal/DefaultConstructorMarker;)V",
        );
        assert_eq!(visible.len(), 2);
    }

    #[test]
    fn initializer_completeness_accepts_literal_ellipsis() {
        assert!(is_complete_kotlin_expression("logger.info(\"Loading...\")"));
        assert!(!is_complete_kotlin_expression("/* unresolved */"));
        assert!(!is_complete_kotlin_expression("opaque"));
    }

    #[test]
    fn simple_getter_matching_observes_identifier_boundaries() {
        assert!(is_simple_field_getter("return this.bind", "bind"));
        assert!(is_simple_field_getter("return this.bind$delegate", "bind"));
        assert!(!is_simple_field_getter(
            "return this.bindValue.get()",
            "bind"
        ));
    }

    #[test]
    fn specialized_enum_entry_body_is_merged_into_entry_list() {
        let mut host = "enum class Mode {\n    FIRST,\n    SECOND;\n}\n".to_string();
        let child = "object FIRST : Mode {\n    fun value(): Int {\n        return 1\n    }\n}";
        merge_enum_entry_declaration(&mut host, "FIRST", child);
        assert!(host.contains(
            "    FIRST {\n        fun value(): Int {\n            return 1\n        }\n    },"
        ));
        assert!(!host.contains("object FIRST"));
    }
}
