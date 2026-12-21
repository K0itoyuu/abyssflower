use super::{invalid, kotlin, DexRepository};
use crate::{
    decompiler::{enforce_size, source_diagnostics, validate_class_name},
    kotlin::writer::{render_kotlin_group_into, KotlinGroupContext},
    DecompileDiagnostic, DecompileError, DecompileLanguage as Lang, DecompileOutput, Decompiler,
    DiagnosticLevel, Result,
};
use droidsaw_dex::{
    classes::{decompile_class_ext_with_census, EnumInlineMap, TypeToClassDefMap},
    r8_inversion::build_trampoline_census,
};
use rayon::prelude::*;
use std::path::Path;

fn output(name: &str, language: Lang, source: String) -> Result<DecompileOutput> {
    validate_class_name(name)?;
    let mut diagnostics = source_diagnostics(&source);
    for diagnostic in &mut diagnostics {
        diagnostic.message.push_str(" in ");
        diagnostic.message.push_str(name);
    }
    if source.contains("// Allocation without constructor for ") {
        diagnostics.push(warning(format!("Allocation without constructor in {name}")));
    }
    if source.contains("// Unmatched monitor exit") {
        diagnostics.push(warning(format!("Incomplete synchronized region in {name}")));
    }
    if source.contains("// Failed to decompile") || source.contains("TODO(\"unrecovered") {
        diagnostics.push(warning(format!(
            "Some Android members could not be fully recovered in {name}"
        )));
    }
    Ok(DecompileOutput {
        class_name: name.into(),
        source,
        language,
        diagnostics,
    })
}
fn warning(message: String) -> DecompileDiagnostic {
    DecompileDiagnostic {
        level: DiagnosticLevel::Warning,
        message,
    }
}

/// Kotlin companion properties may be initialized in the host's <clinit>.
/// Keep only the earlier half of such a pair until its partner's shard.
#[derive(Default)]
struct CompanionPairs(std::collections::BTreeMap<usize, Vec<crate::ClassFile>>);
impl CompanionPairs {
    fn gather(
        &mut self,
        classes: &mut Vec<crate::ClassFile>,
        shard: usize,
        location: impl Fn(&str) -> Option<usize>,
    ) {
        use crate::classfile::attribute::Attribute;
        use crate::kotlin::metadata::{parse_kotlin_metadata, ClassKind};
        let mut ready = self.0.remove(&shard).unwrap_or_default();
        for class in classes.drain(..) {
            let partner = class.attributes.iter().find_map(|attribute| {
                let Attribute::RuntimeVisibleAnnotations(annotations) = attribute else {
                    return None;
                };
                let declaration = parse_kotlin_metadata(annotations)?.class?;
                if declaration.flags.class_kind() == ClassKind::CompanionObject {
                    return location(class.this_class.rsplit_once('$')?.0);
                }
                let companion = declaration.companion_object_name?;
                location(&format!("{}${companion}", class.this_class))
            });
            if let Some(later) = partner.filter(|index| *index > shard) {
                self.0.entry(later).or_default().push(class);
            } else {
                ready.push(class);
            }
        }
        *classes = ready;
    }
}
impl DexRepository {
    pub fn decompile_into(
        &self,
        language: Lang,
        filter: Option<&str>,
        mut emit: impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        let selected = filter
            .map(|n| {
                self.find(n)
                    .ok_or_else(|| invalid(format!("class {n} not found")))
            })
            .transpose()?;
        // Bound live IR on large multidex inputs. Emit each family only when
        // its last shard has been visited, keeping nested classes together.
        let streaming = filter.is_none()
            && matches!(language, Lang::Auto | Lang::Kotlin)
            && self.files.len() > 1
            && self.files.iter().map(|f| f.classes().len()).sum::<usize>() > 8192;
        let mut last_shard = std::collections::HashMap::new();
        if streaming {
            for (index, file) in self.files.iter().enumerate() {
                for class in file.classes() {
                    last_shard.insert(class.name().split('$').next().unwrap(), index);
                }
            }
        }
        let mut fragments = crate::kotlin::writer::KotlinFragments::default();
        let mut pairs = CompanionPairs::default();
        let mut owner_cache = kotlin::OwnerCache::default();
        let mut kotlin_classes = Vec::new();
        // Give workers more than one class per wave to absorb outliers.
        // Keep both the ordered output buffer and speculative work bounded.
        let batch_size = (rayon::current_num_threads() * 8).min(64);
        let target =
            selected.map(|loc| self.files[loc.dex_id].classes()[loc.class_index as usize].name());
        // Kotlin multifile parts render under their facade name, which
        // need not be a prefix of the selected binary name.
        let mut requested_kotlin = false;
        for (dex_id, file) in self.files.iter().enumerate() {
            let matches =
                |i: u32| selected.is_none_or(|loc| loc.dex_id == dex_id && loc.class_index == i);
            let relevant = file
                .classes()
                .iter()
                .filter(|class| {
                    matches(class.index)
                        || (matches!(language, Lang::Kotlin | Lang::Auto)
                            && target.is_some_and(|name| {
                                name.split('$').next() == class.name().split('$').next()
                            }))
                })
                .collect::<Vec<_>>();
            if relevant.is_empty() {
                continue;
            }
            let defer = streaming && file.paged.is_some();
            let file = file.scoped()?;
            if language == Lang::Smali {
                for c in relevant {
                    emit(output(c.name(), language, file.smali(c.index)?)?)?;
                }
                continue;
            }
            let analysis = file.analyze()?;
            let dex = file.view();
            let mut java = Vec::new();
            let start = kotlin_classes.len();
            let mut wrappers = Vec::new();
            if language == Lang::Java {
                java.extend(relevant.into_iter().map(|c| (c, None)));
            } else {
                // Workers share the immutable semantic model. Commit results in
                // class order so errors, companion pairs and fallbacks are stable.
                for chunk in relevant.chunks(batch_size * 8) {
                    let lifted = chunk
                        .par_iter()
                        .map(|&class| {
                            kotlin::metadata(&dex, class)?
                                .map(|annotation| {
                                    kotlin::kotlin_class(&analysis, class, annotation, defer)
                                })
                                .transpose()
                        })
                        .collect::<Vec<_>>();
                    for (&class, result) in chunk.iter().zip(lifted) {
                        let mut diagnostic = None;
                        match result {
                            Ok(Some(cf)) => {
                                requested_kotlin |= matches(class.index);
                                kotlin_classes.push(cf);
                                continue;
                            }
                            _ if !matches(class.index) => continue,
                            Ok(None)
                                if target.is_none()
                                    && analysis.lambdas.contains_key(class.name()) =>
                            {
                                wrappers.push(class);
                                continue;
                            }
                            Ok(None) if language == Lang::Kotlin => {
                                return Err(DecompileError::InvalidKotlinMetadata)
                            }
                            Err(e) if language == Lang::Kotlin => return Err(e),
                            Err(e) => {
                                diagnostic = Some(warning(format!(
                                    "Kotlin recovery failed for {}: {e}. Emitted Java",
                                    class.name()
                                )))
                            }
                            Ok(None) => {}
                        }
                        java.push((class, diagnostic));
                    }
                }
            }
            // A synthetic SAM class is dispensable only after its Kotlin owner
            // was successfully lifted. Java fallback still needs that definition.
            if !wrappers.is_empty() {
                let lifted = kotlin_classes[start..]
                    .iter()
                    .map(|c| c.this_class.as_str())
                    .collect::<std::collections::HashSet<_>>();
                for wrapper in wrappers {
                    if !lifted.contains(analysis.lambdas[wrapper.name()].owner.as_str()) {
                        if language == Lang::Kotlin {
                            return Err(DecompileError::InvalidKotlinMetadata);
                        }
                        java.push((wrapper, None));
                    }
                }
            }
            // Initialize the external fallback only for unsupported instructions.
            let fallback = std::sync::OnceLock::new();
            for batch in java.chunks(batch_size) {
                let results = batch
                    .par_iter()
                    .map(|(class, diagnostic)| {
                        let mut out = match kotlin::java_class(&analysis, class) {
                            Ok(cf) => {
                                output(class.name(), Lang::Java, crate::codegen::render_class(&cf))?
                            }
                            Err(error) => {
                                let model = &analysis.model;
                                let (census, types, enums) = fallback.get_or_init(|| {
                                    let types = TypeToClassDefMap::build(model);
                                    let enums = EnumInlineMap::build(model, dex.buf(), &types);
                                    (build_trampoline_census(model), types, enums)
                                });
                                let def = model
                                    .class_defs
                                    .get(class.index as usize)
                                    .ok_or_else(|| invalid("missing DEX class"))?;
                                let source = decompile_class_ext_with_census(
                                    model,
                                    dex.buf(),
                                    def,
                                    Some(enums),
                                    Some(types),
                                    Some(census),
                                );
                                let mut out = output(class.name(), Lang::Java, source)?;
                                out.diagnostics.push(warning(format!(
                                    "Java fallback for {}: {error}",
                                    class.name()
                                )));
                                out
                            }
                        };
                        out.diagnostics.extend(diagnostic.clone());
                        Ok(out)
                    })
                    .collect::<Result<Vec<_>>>()?;
                for result in results {
                    emit(result)?;
                }
            }
            if streaming {
                drop(fallback);
                let model = defer.then_some(analysis);
                let restore = |cf: &crate::ClassFile, method: &crate::classfile::member::Method| {
                    let model = model.as_ref()?;
                    let loc = self.find(&cf.this_class)?;
                    if loc.dex_id != dex_id {
                        return None;
                    }
                    // lift_class preserves the DEX method order, including overloads.
                    let index = cf.methods.iter().position(|m| std::ptr::eq(m, method))?;
                    let members = model.file.members(loc.class_index).ok()?;
                    let encoded = members.methods().nth(index)?;
                    model.method_ir(encoded).ok()
                };
                pairs.gather(&mut kotlin_classes, dex_id, |name| {
                    self.find(name).map(|loc| loc.dex_id)
                });
                let owners = owner_cache.resolve(self, &kotlin_classes)?;
                let mut context = KotlinGroupContext::with_owners(&kotlin_classes, &owners);
                if defer {
                    context.register_fallback = Some(&restore);
                }
                fragments.push_shard(
                    &kotlin_classes,
                    &context,
                    |family| last_shard[family] <= dex_id,
                    |unit| -> Result<()> {
                        emit(output(&unit.class_name, Lang::Kotlin, unit.source)?)
                    },
                )?;
                kotlin_classes.clear();
            }
        }
        for unit in fragments.finish() {
            emit(output(&unit.class_name, Lang::Kotlin, unit.source)?)?;
        }
        if requested_kotlin && !streaming {
            let owners = if target.is_some() {
                owner_cache.resolve(self, &kotlin_classes)?
            } else {
                Vec::new()
            };
            let context = KotlinGroupContext::with_owners(&kotlin_classes, &owners);
            let facade = target.and_then(|name| {
                let metadata = context.metadata(name)?;
                let class = context.get(name)?;
                (metadata.kind == crate::kotlin::metadata::MetadataKind::MultiFilePart)
                    .then(|| crate::kotlin::writer::multi_file_facade_name(class, metadata))
            });
            let mut count = 0;
            render_kotlin_group_into(&kotlin_classes, &context, |unit| -> Result<()> {
                if target.is_none_or(|n| {
                    n == unit.class_name
                        || facade.as_deref() == Some(unit.class_name.as_str())
                        || n.strip_prefix(&unit.class_name)
                            .is_some_and(|suffix| suffix.starts_with('$'))
                }) {
                    emit(output(&unit.class_name, Lang::Kotlin, unit.source)?)?;
                    count += 1;
                }
                Ok(())
            })?;
            if target.is_some() && count == 0 {
                return Err(invalid("no Kotlin source unit for selected class"));
            }
        }
        Ok(())
    }
}

impl Decompiler {
    /// Decompile a selected class. Source-level nested declarations are emitted
    /// with their declaring class. Smali always addresses a single DEX class.
    pub fn decompile_android_class(
        &self,
        path: impl AsRef<Path>,
        class_name: &str,
    ) -> Result<DecompileOutput> {
        let repo = DexRepository::open(path, self.options())?;
        let mut result = None;
        repo.decompile_into(self.options().language, Some(class_name), |out| {
            result = Some(out);
            Ok(())
        })?;
        result.ok_or_else(|| invalid("class has no source unit"))
    }
    pub fn decompile_dex_into(
        &self,
        bytes: &[u8],
        emit: impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        enforce_size(bytes.len() as u64, self.options().max_class_size)?;
        DexRepository::parse(bytes)?.decompile_into(self.options().language, None, emit)
    }
    pub fn decompile_dex(&self, bytes: &[u8]) -> Result<Vec<DecompileOutput>> {
        let mut out = Vec::new();
        self.decompile_dex_into(bytes, |o| {
            out.push(o);
            Ok(())
        })?;
        out.sort_by(|a, b| a.class_name.cmp(&b.class_name));
        Ok(out)
    }
    pub fn decompile_apk_into(
        &self,
        path: impl AsRef<Path>,
        emit: impl FnMut(DecompileOutput) -> Result<()>,
    ) -> Result<()> {
        DexRepository::from_apk(path, self.options())?.decompile_into(
            self.options().language,
            None,
            emit,
        )
    }
    pub fn decompile_apk(&self, path: impl AsRef<Path>) -> Result<Vec<DecompileOutput>> {
        let mut out = Vec::new();
        self.decompile_apk_into(path, |o| {
            out.push(o);
            Ok(())
        })?;
        out.sort_by(|a, b| a.class_name.cmp(&b.class_name));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kotlin::writer::KotlinFragments;

    #[test]
    fn external_signatures_are_shared_without_retaining_method_graphs() {
        let repo = DexRepository::from_apk(
            "tests/android/multi.apk",
            &crate::DecompileOptions {
                low_memory: true,
                ..Default::default()
            },
        )
        .unwrap();
        let local = repo.find("A$Companion").unwrap();
        let classes = [repo.files()[local.dex_id]
            .analyze()
            .unwrap()
            .lower_class(local.class_index)
            .unwrap()];
        let mut cache = kotlin::OwnerCache::default();
        let first = cache.resolve(&repo, &classes).unwrap();
        let second = cache.resolve(&repo, &classes).unwrap();
        let host = first
            .iter()
            .position(|owner| owner.this_class == "A")
            .unwrap();
        assert!(std::sync::Arc::ptr_eq(&first[host], &second[host]));
        assert!(!first[host].methods.is_empty());
        assert!(first[host]
            .methods
            .iter()
            .all(|m| m.ir().is_none() && m.code().is_none()));
    }

    #[test]
    fn deferred_graphs_can_be_recovered_from_the_active_dex() {
        let file = crate::DexFile::parse(include_bytes!("../../tests/android/data.dex").as_slice())
            .unwrap();
        let model = file.analyze().unwrap();
        let mut deferred = 0;
        for class in file.classes() {
            let annotation = kotlin::metadata(&file.view(), class).unwrap().unwrap();
            let eager = kotlin::kotlin_class(&model, class, annotation.clone(), false).unwrap();
            let paged = kotlin::kotlin_class(&model, class, annotation, true).unwrap();
            let members = file.members(class.index).unwrap();
            for ((before, after), encoded) in eager
                .methods
                .iter()
                .zip(&paged.methods)
                .zip(members.methods())
            {
                if before.ir().is_some() && after.ir().is_none() {
                    assert!(after.code().is_some());
                    assert_eq!(before.ir().unwrap(), &model.method_ir(encoded).unwrap());
                    deferred += 1;
                }
            }
        }
        assert!(deferred > 0);
    }

    #[test]
    fn release_graphs_between_companion_and_host_in_either_order() {
        let repo = DexRepository::from_apk("tests/android/multi.apk", &Default::default()).unwrap();
        let mut expected = String::new();
        repo.decompile_into(Lang::Auto, Some("A"), |unit| {
            expected = unit.source;
            Ok(())
        })
        .unwrap();
        assert!(expected.contains("companion object"));
        for order in [["A", "A$Companion"], ["A$Companion", "A"]] {
            let mut fragments = KotlinFragments::default();
            let mut pairs = CompanionPairs::default();
            let mut results = Vec::new();
            for (i, name) in order.iter().enumerate() {
                let loc = repo.find(name).unwrap();
                let file = &repo.files[loc.dex_id];
                let mut classes = vec![file
                    .analyze()
                    .unwrap()
                    .lower_class(loc.class_index)
                    .unwrap()];
                pairs.gather(&mut classes, i, |n| order.iter().position(|s| *s == n));
                let owners = kotlin::OwnerCache::default()
                    .resolve(&repo, &classes)
                    .unwrap();
                fragments
                    .push_shard(
                        &classes,
                        &KotlinGroupContext::with_owners(&classes, &owners),
                        |_| i == 1,
                        |unit| -> Result<()> {
                            results.push(unit);
                            Ok(())
                        },
                    )
                    .unwrap();
                if i == 0 {
                    assert!(results.is_empty());
                }
            }
            results.extend(fragments.finish());
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].class_name, "A");
            assert_eq!(results[0].source, expected);
        }
    }
}
