//! Kotlin decompilation tests using unmodified JetBrains compiler/testData cases.
//! See kotlin_data/README.md for the pinned revision and regeneration commands.

use abyssflower_lib::classfile::attribute::Attribute;
use abyssflower_lib::kotlin::metadata::parse_kotlin_metadata;
use abyssflower_lib::kotlin::writer::{
    is_kotlin_class, render_kotlin_class, render_kotlin_group, KotlinSourceUnit,
};
use abyssflower_lib::ClassFile;
use std::path::{Path, PathBuf};

fn corpus_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/kotlin_classes")
}

fn collect_classes(directory: &Path, paths: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_classes(&path, paths);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "class")
        {
            paths.push(path);
        }
    }
}

fn fixture_classes(fixture: &str) -> Vec<ClassFile> {
    let mut paths = Vec::new();
    collect_classes(&corpus_root().join(fixture), &mut paths);
    paths.sort();
    assert!(!paths.is_empty(), "No compiled official fixture: {fixture}");
    paths
        .into_iter()
        .map(|path| {
            ClassFile::parse(&std::fs::read(&path).unwrap())
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        })
        .collect()
}

fn fixture_units(fixture: &str) -> Vec<KotlinSourceUnit> {
    let units = render_kotlin_group(&fixture_classes(fixture));
    assert!(!units.is_empty(), "No Kotlin output for {fixture}");
    for unit in &units {
        for placeholder in [" = ...", "{ ... }", "// Failed to parse Kotlin metadata"] {
            assert!(
                !unit.source.contains(placeholder),
                "{fixture}/{} contains {placeholder}:\n{}",
                unit.class_name,
                unit.source
            );
        }
    }
    units
}

fn fixture_source(fixture: &str, class: &str) -> String {
    fixture_units(fixture)
        .into_iter()
        .find(|unit| unit.class_name == class)
        .unwrap_or_else(|| panic!("Missing source unit {fixture}/{class}"))
        .source
}

macro_rules! official_case {
    ($test:ident, $fixture:literal, $class:literal, $($expected:literal),+ $(,)?) => {
        #[test]
        fn $test() {
            let source = fixture_source($fixture, $class);
            $(assert!(
                source.contains($expected),
                "Official fixture {}/{} must contain {:?}:\n{}",
                $fixture, $class, $expected, source
            );)+
        }
    };
}

official_case!(
    data_class,
    "data_class",
    "A",
    "data class A",
    "val x: Int",
    "val y: String",
);
official_case!(
    mutable_data_class,
    "mutable_data_class",
    "A",
    "data class A",
    "var string: String",
);
official_case!(
    generic_data_class,
    "generic_data_class",
    "A",
    "data class A<T>",
    "val x: T",
);
official_case!(
    bounded_generics,
    "bounded_generics",
    "B",
    "data class B<out T : A>",
    "val a: T",
);
official_case!(singleton, "singleton", "A", "object A", "val x: Int", "610",);
official_case!(
    companion,
    "companion",
    "A",
    "class A",
    "companion object Companion",
    "val prop: String",
    "fun test(): String",
);
official_case!(
    interface_companion,
    "interface_companion",
    "A",
    "interface A",
    "companion object Companion",
    "fun test(): String",
);
official_case!(
    sealed_class,
    "sealed_class",
    "Season",
    "sealed class Season",
    "class Warm",
    "class Cold",
    ": Season",
);
official_case!(
    sealed_objects,
    "sealed_objects",
    "Season",
    "sealed class Season",
    "object Warm",
    "object Cold",
    ": Season",
);
official_case!(
    enum_class,
    "enum_class",
    "Season",
    "enum class Season",
    "WINTER",
    "SPRING",
    "SUMMER",
    "AUTUMN",
);
official_case!(
    anonymous_enum_when_declarations,
    "enum_when",
    "WhenInObjectKt",
    "val obj: I = object : I",
    "override fun f(e: E): String",
    "when (e)",
    "E.OK ->",
    "E.NOT_OK ->",
);
official_case!(contravariance, "contravariance", "In", "interface In<in E>",);
official_case!(
    extension,
    "extension",
    "SimpleKt",
    "fun StringBuilder.first(): Char",
    "return this[0]",
);
official_case!(
    suspend_function,
    "suspend_function",
    "InlineUnitFunctionKt",
    "suspend fun f(x: Any?)",
);
official_case!(
    suspend_interface_declaration,
    "suspend_interface",
    "I",
    "interface I",
    "suspend fun problematic()",
);
official_case!(
    inline_reified,
    "inline_reified",
    "IsNullableKt",
    "inline fun <reified T> isNullable(): Boolean",
    "return null is T",
);
official_case!(
    default_arguments,
    "default_arguments",
    "ExtentionFunctionWithOneDefArgKt",
    "fun Int.foo(a: Int = 1, b: String): Int",
    "return a",
);
official_case!(
    default_constructor,
    "default_constructor",
    "A",
    "class A(a: Int = 0)",
    "val a: Int = a",
);
official_case!(
    generic_function,
    "generic_function",
    "InsideGenericLambdaKt",
    "fun <T> block(block: () -> T): T",
    "fun test(): () -> Unit",
);
official_case!(
    destructuring,
    "destructuring",
    "MultiDeclarationKt",
    "val (x, y, z) = a",
);
official_case!(
    range_loop,
    "range_loop",
    "ContinueInForConditionKt",
    "for (i in 1..3)",
    "fun foo(): List<String>?",
);
official_case!(
    mutable_iterable_declarations,
    "for_in_loop",
    "ForInCharSequenceMutKt",
    "var clist",
    "var res1",
    "var s",
    "var res2",
);
official_case!(
    custom_getter,
    "custom_getter",
    "A",
    "val y: String",
    "get()",
    "return \"K\"",
);
official_case!(
    string_template,
    "string_template",
    "TwoArgumentStringTemplateKt",
    "fun stringPlus(x: String?, y: Any?): String",
    "return \"$x$y\"",
);
official_case!(
    safe_call,
    "safe_call",
    "SafeCallWithElvisFoldingKt",
    "fun String.foo(): String?",
    "fun test(a: String?, b: String?, c: String): String",
);
official_case!(
    operator,
    "operator",
    "X",
    "object X",
    "operator fun plusAssign(any: Any)",
);
official_case!(
    enum_exhaustive_when_subject_and_results,
    "enum_exhaustive_when",
    "NoElseExhaustiveKt",
    "when (En.A)",
    "En.A -> \"OK\"",
    "En.B -> \"Fail 1\"",
);
official_case!(
    array_loop_allocation_and_body,
    "array_range_loop",
    "ForPrimitiveIntArrayKt",
    "for (i in 0..4)",
    "val a = IntArray(5)",
    "a[i] = i + 1",
    "sum = sum + el",
);
official_case!(
    iterator_loop,
    "iterator_loop",
    "Kt66017_inlineFromTheSameModuleKt",
    "inline fun <T> Iterable<T>.myForEach(action: (T) -> Unit)",
    "for (element in ",
);

#[test]
fn every_official_fixture_has_decodable_metadata_and_renders() {
    let mut fixtures = std::fs::read_dir(corpus_root())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    fixtures.sort();
    assert_eq!(fixtures.len(), 29);
    for fixture in fixtures {
        let classes = fixture_classes(&fixture);
        assert!(classes.iter().any(is_kotlin_class), "{fixture}");
        for class in classes.iter().filter(|class| is_kotlin_class(class)) {
            let annotations = class
                .attributes
                .iter()
                .find_map(|attribute| match attribute {
                    Attribute::RuntimeVisibleAnnotations(annotations) => {
                        Some(annotations.as_slice())
                    }
                    _ => None,
                });
            assert!(
                annotations.and_then(parse_kotlin_metadata).is_some(),
                "Invalid metadata: {fixture}/{}",
                class.this_class
            );
        }
        fixture_units(&fixture);
    }
}

#[test]
fn single_class_rendering_suppresses_generated_data_class_members() {
    let classes = fixture_classes("data_class");
    let class = classes
        .iter()
        .find(|class| class.this_class == "A")
        .unwrap();
    let source = render_kotlin_class(class);
    assert!(source.contains("data class A"));
    for generated in ["fun copy(", "fun component1(", "fun hashCode("] {
        assert!(!source.contains(generated), "{source}");
    }
    assert!(!fixture_source("enum_class", "Season").contains("Enum<"));
}

#[test]
fn companion_and_nested_classes_are_consumed_by_their_host() {
    let units = fixture_units("companion");
    assert_eq!(units.len(), 2); // A and the top-level file facade.
    let host = units.iter().find(|unit| unit.class_name == "A").unwrap();
    assert_eq!(host.source.matches("companion object Companion").count(), 1);
    assert!(!units.iter().any(|unit| unit.class_name.contains('$')));

    let units = fixture_units("sealed_objects");
    assert_eq!(units.len(), 2); // Season and the top-level file facade.
    assert!(!units.iter().any(|unit| unit.class_name.contains('$')));

    let units = fixture_units("enum_when");
    assert!(!units
        .iter()
        .any(|unit| unit.class_name.contains("WhenMappings")));
    assert!(units
        .iter()
        .all(|unit| !unit.source.contains("Synthetic class")));
}

#[test]
fn suspend_jvm_signature_preserves_continuation_only_in_metadata() {
    let classes = fixture_classes("suspend_function");
    let class = classes
        .iter()
        .find(|class| class.this_class == "InlineUnitFunctionKt")
        .unwrap();
    let annotations = class
        .attributes
        .iter()
        .find_map(|attribute| match attribute {
            Attribute::RuntimeVisibleAnnotations(annotations) => Some(annotations.as_slice()),
            _ => None,
        });
    let metadata = parse_kotlin_metadata(annotations.unwrap()).unwrap();
    let function = metadata
        .package
        .unwrap()
        .functions
        .into_iter()
        .find(|function| function.name == "f")
        .unwrap();
    let signature = function.jvm_signature.unwrap();
    assert_eq!(signature.name.as_deref().unwrap_or(&function.name), "f");
    assert_eq!(
        signature.descriptor.as_deref(),
        Some("(Ljava/lang/Object;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;")
    );
    let source = render_kotlin_class(class);
    assert!(!source.contains("Continuation"), "{source}");
    assert!(!source.contains("$completion"), "{source}");
    assert!(!source.contains("checkNotNullParameter"), "{source}");
}

#[test]
fn parallel_group_rendering_is_deterministic() {
    let mut classes = fixture_classes("companion");
    classes.extend(fixture_classes("sealed_objects"));
    let expected = render_kotlin_group(&classes);
    assert_eq!(expected.len(), 4);
    for _ in 0..8 {
        assert_eq!(render_kotlin_group(&classes), expected);
    }
}

#[test]
fn restores_named_arguments_and_singleton_property_access() {
    let source = fixture_source("default_arguments", "ExtentionFunctionWithOneDefArgKt");
    assert!(source.contains("1.foo(b = \"b\")"), "{source}");
    assert!(!source.contains("$default"), "{source}");
    let source = fixture_source("singleton", "SimpleObjectKt");
    assert!(source.contains("A.x"), "{source}");
    assert!(!source.contains("INSTANCE"), "{source}");
    assert!(!source.contains("getX()"), "{source}");
}

#[test]
fn preserves_initializers_and_all_destructuring_return_paths() {
    let source = fixture_source("data_class", "TwoValParamsKt");
    assert!(source.contains("val a = A(42, \"OK\")"), "{source}");
    let source = fixture_source("destructuring", "MultiDeclarationKt");
    assert!(source.contains("val (x, y, z) = a"), "{source}");
    assert!(source.contains("return if"), "{source}");
    assert!(
        source.contains("x != 42") && source.contains("y != null"),
        "{source}"
    );
}

#[test]
fn recovers_suspend_implementation_and_nested_lambda_bodies() {
    let source = fixture_source("suspend_interface", "I");
    assert!(source.contains("susp()"), "{source}");
    assert!(!source.contains("suspendImpl"), "{source}");
    let source = fixture_source("generic_function", "InsideGenericLambdaKt");
    assert!(!source.contains("{ invoke() }"), "{source}");
    assert!(source.matches("foo()").count() >= 2, "{source}");
}

#[test]
fn counted_loop_uses_its_real_start_and_one_increment() {
    let source = fixture_source("array_range_loop", "ForPrimitiveIntArrayKt");
    assert!(source.contains("for (i in 0..4)"), "{source}");
    assert!(!source.contains("i++"), "{source}");
}

#[test]
fn reused_slots_keep_their_source_binding_and_render_deterministically() {
    let classes = fixture_classes("for_in_loop");
    let expected = render_kotlin_group(&classes);
    let source = expected
        .iter()
        .find(|unit| unit.class_name == "ForInCharSequenceMutKt")
        .unwrap();
    assert!(source.source.contains("listOf(*"), "{}", source.source);
    assert!(
        !source.source.contains("lateinit var ch: String"),
        "{}",
        source.source
    );
    for _ in 0..16 {
        assert_eq!(render_kotlin_group(&classes), expected);
    }
}

#[test]
fn nullable_loop_input_is_evaluated_once_and_failure_returns_from_the_method() {
    let source = fixture_source("range_loop", "ContinueInForConditionKt");
    let body = source.split_once("fun box(): String").unwrap().1;
    assert_eq!(body.matches("foo()").count(), 1, "{source}");
    assert!(body.contains("return \"Fail\""), "{source}");
    assert!(body.contains("return \"OK\""), "{source}");
    assert!(!body.contains("break"), "{source}");
    assert_eq!(body.matches(".iterator()").count(), 1, "{source}");
}

#[test]
fn inlined_nonlocal_return_stays_inside_the_iterator_loop() {
    let source = fixture_source("iterator_loop", "Kt66017_inlineFromTheSameModuleKt");
    let body = source.split_once("fun box(): String").unwrap().1;
    let successful_return = body.find("return \"OK\"").unwrap();
    let failed_return = body.find("return \"Fail\"").unwrap();
    assert!(body[..successful_return].contains("for ("), "{source}");
    assert!(body[..successful_return].contains("if ("), "{source}");
    assert!(successful_return < failed_return, "{source}");
    assert!(!body.contains("break"), "{source}");
    assert!(body.contains("as Iterable<*>"), "{source}");
    let method = source.split_once("inline fun myRepeat").unwrap().0;
    assert_eq!(method.matches("this.iterator()").count(), 1, "{source}");
    assert!(!method.contains("for (element in this)"), "{source}");
}

#[test]
fn anonymous_objects_and_delayed_inline_bindings_are_renderable() {
    let source = fixture_source("bounded_generics", "TypeParameterWithNonTrivialBoundKt");
    assert_eq!(source.matches("object : A {}").count(), 2, "{source}");
    assert!(!source.contains("$box$b"), "{source}");
    assert!(
        source.contains("`$this$filterIsInstanceTo$iv$iv` ="),
        "{source}"
    );
    assert!(source.contains("ArrayList<Any?>()"), "{source}");
    assert!(source.contains("as List<*>"), "{source}");
    assert!(source.contains(".first()"), "{source}");
    assert!(!source.contains("CollectionsKt"), "{source}");
}

#[test]
fn short_circuit_values_stay_inside_their_expression_scope() {
    let source = fixture_source("safe_call", "SafeCallWithElvisFoldingKt");
    assert!(source.contains("?:"), "{source}");
    assert!(!source.contains("__abyss_stack_"), "{source}");
}
