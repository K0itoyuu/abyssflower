use abyssflower_lib::{
    dex::{
        instructions,
        resources::{decode_xml, AndroidResources},
    },
    DecompileError, DecompileLanguage as Lang, DecompileOptions, Decompiler, DexFile,
    DexRepository,
};
use std::process::Command;

const FLOW: &[u8] = include_bytes!("android/flow.dex");
const APK: &str = "tests/android/multi.apk";
const DATA: &[u8] = include_bytes!("android/data.dex");

#[test]
fn dex_indexes_code_debug_handlers_and_ssa() {
    let file = DexFile::parse(FLOW).unwrap();
    assert_eq!(file.header().version(), 35);
    assert_eq!(file.classes()[0].name(), "fixture/AndroidFlow");
    let dex = file.view();
    let members = file.members(0).unwrap();
    let analysis = file.analyze().unwrap();
    let find = |name: &str| {
        *members
            .methods()
            .find(|m| dex.method_signature(m.method_idx).unwrap().contains(name))
            .unwrap()
    };
    let choose = find("->choose(ZII)I");
    let join = analysis.method(&choose).unwrap();
    assert!(join
        .ssa
        .blocks
        .values()
        .any(|b| b.phis.iter().any(|p| p.operands.len() == 2)));
    assert!(!join.types.types.is_empty());
    let _body = join.structured();
    let handler = file.code(find("->divide").code_off).unwrap();
    let catch = handler.handler_for(&handler.tries[0]).unwrap();
    assert_eq!(
        dex.type_descriptor(catch.catches[0].0).unwrap(),
        "Ljava/lang/ArithmeticException;"
    );
    let switch = analysis.method(&find("->table")).unwrap();
    let Some(abyssflower_lib::ir::Terminator::Switch { cases, .. }) =
        switch.terminator(switch.cfg.entry.0)
    else {
        panic!("missing switch")
    };
    let lowered = analysis.lower_class(0).unwrap();
    let method = lowered.methods.iter().find(|m| m.name == "table").unwrap();
    let cfg = abyssflower_lib::cfg::builder::build(method.code().unwrap());
    let Some(abyssflower_lib::ir::Terminator::Switch { cases: shared, .. }) =
        cfg.terminator(cfg.entry().succs[0])
    else {
        panic!("missing shared switch")
    };
    assert_eq!(
        cases.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        shared.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    let table = file.code(find("->table").code_off).unwrap();
    let insns = instructions(&table).unwrap();
    assert!(insns.iter().any(|i| i.payload.is_some()));
    assert_eq!(
        insns.iter().map(|i| i.units).sum::<usize>(),
        table.insns_size()
    );
    assert!(!file
        .debug_info(&table)
        .unwrap()
        .unwrap()
        .positions()
        .is_empty());
}

#[test]
fn apk_order_cross_file_resolution_and_grouping() {
    let repo = DexRepository::from_apk(APK, &Default::default()).unwrap();
    assert_eq!(repo.files().len(), 2);
    assert_eq!(repo.files()[0].header().version(), 37);
    assert_eq!(repo.files()[1].header().version(), 39);
    assert_eq!(repo.find("LA;").unwrap().dex_id, 0);
    assert_eq!(
        repo.resolve_method("A$Companion", "test", "()Ljava/lang/String;")
            .unwrap()
            .unwrap()
            .0,
        1
    );
    assert_eq!(
        repo.resolve_method("A$Companion", "test", "()I").unwrap(),
        None
    );
    let all = Decompiler::default().decompile_apk(APK).unwrap();
    assert!(all
        .iter()
        .all(|o| o.class_name != "A$Companion" && o.diagnostics.is_empty()));
    let host = all.iter().find(|o| o.class_name == "A").unwrap();
    assert_eq!(host.language, Lang::Kotlin);
    assert!(host.source.contains("companion object") && host.source.contains("return result"));
    assert!(all
        .iter()
        .any(|o| o.language == Lang::Java && o.source.contains("switch (")));
    assert!(all
        .iter()
        .any(|o| o.source.contains("a ?: (b?.foo()) ?: c")));
}

#[test]
fn paged_apk_matches_resident_output_and_can_be_reused_after_cancellation() {
    let options = DecompileOptions {
        low_memory: true,
        ..Default::default()
    };
    let paged = DexRepository::from_apk(APK, &options).unwrap();
    let resident = DexRepository::from_apk(APK, &Default::default()).unwrap();
    let read = |repo: &DexRepository, lang, filter: Option<&str>| {
        let mut results = Vec::new();
        repo.decompile_into(lang, filter, |unit| {
            results.push((
                unit.class_name,
                unit.language,
                unit.source,
                unit.diagnostics,
            ));
            Ok(())
        })
        .unwrap();
        results
    };
    let cancelled = paged.decompile_into(Lang::Auto, None, |_| {
        Err(DecompileError::Android("stop".into()))
    });
    assert!(matches!(cancelled, Err(DecompileError::Android(message)) if message == "stop"));
    for (lang, filter) in [
        (Lang::Auto, None),
        (Lang::Java, None),
        (Lang::Smali, None),
        (Lang::Kotlin, Some("A$Companion")),
    ] {
        assert_eq!(read(&resident, lang, filter), read(&paged, lang, filter));
    }
    let signature = "()Ljava/lang/String;";
    assert_eq!(
        paged
            .resolve_method("A$Companion", "test", signature)
            .unwrap(),
        resident
            .resolve_method("A$Companion", "test", signature)
            .unwrap()
    );
    let limited = DecompileOptions {
        max_archive_entry_size: 12,
        ..options
    };
    assert!(matches!(
        DexRepository::from_apk(APK, &limited),
        Err(DecompileError::InputTooLarge { .. })
    ));
}

#[test]
fn metadata_and_forced_languages() {
    let out = Decompiler::default().decompile_dex(DATA).unwrap();
    assert!(out
        .iter()
        .any(|o| o.source.contains("data class A(val x: Int, val y: String)")));
    let forced = |language| {
        Decompiler::new(DecompileOptions {
            language,
            ..Default::default()
        })
    };
    let java = forced(Lang::Java).decompile_dex(DATA).unwrap();
    assert!(java
        .iter()
        .all(|o| o.language == Lang::Java && !o.source.contains("data class")));
    assert!(matches!(
        forced(Lang::Kotlin).decompile_dex(FLOW),
        Err(DecompileError::InvalidKotlinMetadata)
    ));
    let smali = forced(Lang::Smali).decompile_dex(FLOW).unwrap();
    let text = &smali[0].source;
    for s in [
        ".class public final Lfixture/AndroidFlow;",
        ".catch Ljava/lang/ArithmeticException;",
        ".line ",
        ".packed-switch",
        "shl-long",
    ] {
        assert!(text.contains(s), "{s} absent from {text}");
    }
}

#[test]
fn d8_r8_and_desugared_code() {
    for bytes in [FLOW, include_bytes!("android/optimized.dex").as_slice()] {
        let source = &Decompiler::default().decompile_dex(bytes).unwrap()[0].source;
        assert!(source.contains("ArithmeticException") && source.contains(" << "));
        assert!(source.contains("for (") || source.contains("while ("));
    }
    let lambda = include_bytes!("android/lambda.dex").as_slice();
    let file = DexFile::parse(lambda).unwrap();
    assert_eq!(file.header().version(), 38);
    assert_eq!(file.view().call_site_count().unwrap(), 1);
    assert!(file.smali(0).unwrap().contains("invoke-custom"));
    assert!(Decompiler::default().decompile_dex(lambda).unwrap()[0]
        .source
        .contains("() ->"));
    let out = Decompiler::default()
        .decompile_dex(include_bytes!("android/desugared.dex"))
        .unwrap();
    assert!(out
        .iter()
        .any(|o| o.source.contains("implements java.lang.Runnable")));
}

#[test]
fn binary_manifest_table_and_reference_resolution() {
    let mut apk = AndroidResources::open(APK, &Default::default()).unwrap();
    assert!(apk
        .manifest()
        .unwrap()
        .contains("package=\"org.abyssflower.fixture\""));
    assert!(apk
        .xml("res/xml/config.xml")
        .unwrap()
        .contains("@string/label"));
    let table = apk.table.as_ref().unwrap();
    let id = table.lookup("string/label").unwrap();
    assert!(table
        .format_entry(id, &table.values(id)[0].value)
        .contains("Abyss & Flower"));
    assert!(decode_xml(&[3, 0, 8, 0], None).is_err());
}

#[test]
fn resources_follow_renamed_paths_in_the_table() {
    use std::io::{Read, Write};
    let mut original = zip::ZipArchive::new(std::fs::File::open(APK).unwrap()).unwrap();
    let path = std::env::temp_dir().join(format!("abyssflower-renamed-{}.apk", std::process::id()));
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    let renamed = "r/x/abc/config.xml";
    let old = "res/xml/config.xml";
    for (input, output) in [("resources.arsc", "resources.arsc"), (old, renamed)] {
        let mut bytes = Vec::new();
        original
            .by_name(input)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        if input == "resources.arsc" {
            let pos = bytes
                .windows(old.len())
                .position(|s| s == old.as_bytes())
                .unwrap();
            bytes[pos..pos + old.len()].copy_from_slice(renamed.as_bytes());
        }
        zip.start_file(output, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(&bytes).unwrap();
    }
    zip.start_file(
        "assets/unused.xml",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"unrelated data").unwrap();
    drop(zip.finish().unwrap());
    let mut names = Vec::new();
    AndroidResources::open(&path, &Default::default())
        .unwrap()
        .emit(|name, source| {
            if name == renamed {
                assert!(source.contains("@string/label"));
            }
            names.push(name.to_owned());
            Ok(())
        })
        .unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(names, [renamed, "resources.tsv"]);
}
#[test]
fn limits_corruption_duplicates_and_early_stop() {
    let mut bytes = FLOW.to_vec();
    bytes[4..7].copy_from_slice(b"040");
    assert_eq!(
        DexFile::parse(bytes.clone()).unwrap().header().version(),
        40
    );
    bytes[4..7].copy_from_slice(b"041");
    assert!(DexFile::parse(bytes).is_err());
    assert!(DexFile::parse(&FLOW[..FLOW.len() - 1]).is_err());
    let mut corrupt = FLOW.to_vec();
    corrupt[96..100].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(DexFile::parse(corrupt).is_err());
    assert!(DexRepository::new(vec![
        DexFile::parse(FLOW).unwrap(),
        DexFile::parse(FLOW).unwrap()
    ])
    .is_err());
    let limited = Decompiler::new(DecompileOptions {
        max_archive_entry_size: 12,
        max_class_size: 128,
        ..Default::default()
    });
    assert!(matches!(
        limited.decompile_apk(APK),
        Err(DecompileError::InputTooLarge { .. })
    ));
    assert!(matches!(
        limited.decompile_dex(FLOW),
        Err(DecompileError::InputTooLarge { .. })
    ));
    let mut n = 0;
    let err = Decompiler::default().decompile_apk_into(APK, |_| {
        n += 1;
        Err(DecompileError::Android("stop".into()))
    });
    assert_eq!(n, 1);
    assert!(matches!(err,Err(DecompileError::Android(e)) if e=="stop"));
}

#[test]
fn cli_lists_selects_and_writes_sources() {
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_abyssflower"))
            .arg(APK)
            .args(args)
            .output()
            .unwrap()
    };
    let resident = cli(&["--auto"]);
    let paged = cli(&["--auto", "--low-memory"]);
    assert!(paged.status.success());
    assert_eq!(
        (resident.stdout, resident.stderr),
        (paged.stdout, paged.stderr)
    );
    let list = cli(&["--list-classes"]);
    assert!(list.status.success());
    assert!(String::from_utf8(list.stdout)
        .unwrap()
        .lines()
        .any(|l| l == "fixture.AndroidFlow"));
    let out = std::env::temp_dir().join(format!("abyssflower-android-{}", std::process::id()));
    let dir = out.to_str().unwrap();
    assert!(
        cli(&["--class", "fixture.AndroidFlow", "--smali", "-o", dir])
            .status
            .success()
    );
    assert!(out.join("fixture/AndroidFlow.smali").is_file());
    assert!(!out.join("A.smali").exists());
    assert!(cli(&["--resources", "-o", dir]).status.success());
    assert!(std::fs::read_to_string(out.join("resources.tsv"))
        .unwrap()
        .contains("string/label"));
    assert!(out.join("res/xml/config.xml").is_file());
    assert_eq!(cli(&["--class", "no.such.Class"]).status.code(), Some(1));
    assert_eq!(cli(&["--smali", "--java"]).status.code(), Some(2));
    std::fs::remove_dir_all(out).unwrap();
}

#[test]
fn selected_android_class_has_cross_dex_symbols_and_c_abi_ownership() {
    let out = Decompiler::default()
        .decompile_android_class(APK, "LA$Companion;")
        .unwrap();
    assert_eq!(out.class_name, "A");
    assert!(out.source.contains("return result"));
    assert!(!out.source.contains("ClassCompanionKt.getResult()"));
    let path = std::ffi::CString::new(APK).unwrap();
    let name = c"fixture.AndroidFlow";
    // SAFETY: both arguments are live C strings. Release the result exactly once.
    unsafe {
        let ptr = abyssflower_lib::ffi::abyssflower_decompile_android_class(
            path.as_ptr(),
            name.as_ptr(),
            1,
        );
        assert!(!ptr.is_null());
        let text = std::ffi::CStr::from_ptr(ptr).to_str().unwrap().to_owned();
        abyssflower_lib::ffi::abyssflower_free(ptr);
        assert!(text.contains(".method public static choose(ZII)I"));
    }
}

#[test]
fn range_constructor_survives_receiver_move_and_register_reuse() {
    let mut dex = include_bytes!("android/range.dex").to_vec();
    let file = DexFile::parse(dex.clone()).unwrap();
    let data = file.members(0).unwrap();
    let method = data
        .methods()
        .find(|m| {
            file.view()
                .method_signature(m.method_idx)
                .unwrap()
                .contains("->create(")
        })
        .unwrap();
    let start = method.code_off as usize + 16;
    // Allocate into v1, move the uninitialized object to v0, then reuse v1
    // for argument one. Keep all code addresses and the range call intact.
    assert_eq!(dex[start], 0x22);
    assert_eq!(&dex[start + 4..start + 8], &[0xd8, 6, 7, 6]);
    dex[start + 1] = 1;
    dex[start + 4..start + 8].copy_from_slice(&[0x07, 0x10, 0x12, 0x66]);
    asc_dex::checksum::seal(&mut dex);
    let outputs = Decompiler::default().decompile_dex(&dex).unwrap();
    let out = &outputs[0];
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(out.source.matches("new RangeConstructor(").count(), 1);
    assert!(
        out.source
            .contains("new RangeConstructor(value, 2, 3, 4, 5, 6)"),
        "{}",
        out.source
    );
}
#[test]
fn throwing_before_initialization_keeps_the_old_register_in_the_handler() {
    let mut dex = FLOW.to_vec();
    let file = DexFile::parse(FLOW).unwrap();
    let data = file.members(0).unwrap();
    let method = data
        .methods()
        .find(|m| {
            file.view()
                .method_signature(m.method_idx)
                .unwrap()
                .contains("->divide(")
        })
        .unwrap();
    let start = method.code_off as usize + 16;
    // Reuse divide's six code units and its ArithmeticException handler.
    // v2 holds parameter a until the allocation completes. On the normal
    // edge throw null. On the exceptional edge return the old parameter.
    assert_eq!(
        &dex[start + 12..start + 24],
        &[0, 0, 0, 0, 2, 0, 1, 0, 1, 1, 3, 3]
    );
    dex[start..start + 12].copy_from_slice(&[
        0x12, 0, // const/4 v0, 0
        0x22, 2, 3, 0, // new-instance v2, ArithmeticException
        0x27, 0, // throw v0
        0x0d, 1, // move-exception v1
        0x0f, 2, // return v2
    ]);
    dex[start + 12] = 1; // try starts at the allocation
    dex[start + 23] = 4; // catch starts at move-exception
    asc_dex::checksum::seal(&mut dex);
    let outputs = Decompiler::default().decompile_dex(&dex).unwrap();
    let source = &outputs[0].source;
    let method = source
        .split_once(" divide(")
        .unwrap()
        .1
        .split_once("\n    }")
        .unwrap()
        .0;
    assert!(
        method.contains("// Allocation without constructor for java/lang/ArithmeticException"),
        "{method}"
    );
    assert!(
        method.contains("throw null;") && method.contains("return a;"),
        "{method}"
    );
    assert!(!method.contains("new ArithmeticException("));
}
#[test]
fn malformed_register_branch_and_payload_are_rejected() {
    let file = DexFile::parse(FLOW).unwrap();
    let data = file.members(0).unwrap();
    let method = data
        .methods()
        .find(|m| {
            file.view()
                .method_signature(m.method_idx)
                .unwrap()
                .contains("->table")
        })
        .unwrap();
    let mut code = file.code(method.code_off).unwrap();
    code.registers_size = 1;
    for bytes in [
        &[0x0f, 1][..], // return v1 with only v0 available
        &[0x10, 0],     // return-wide needs a register pair
        &[0x28, 2],     // goto outside the method
        &[0x2b, 0, 4, 0, 0, 0, 0, 0, 0, 3, 1, 0, 0, 0, 0, 0], // switch to an array payload
    ] {
        code.insns = bytes;
        assert!(instructions(&code).is_err(), "{bytes:?}");
    }
}

#[test]
fn kotlin_recovery_survives_d8_rewrites() {
    let units = Decompiler::new(DecompileOptions {
        language: Lang::Kotlin,
        ..Default::default()
    })
    .decompile_dex(include_bytes!("android/recovery.dex"))
    .unwrap();
    let source = |name: &str| {
        units
            .iter()
            .find(|unit| unit.class_name == name)
            .unwrap()
            .source
            .as_str()
    };
    assert!(units.iter().all(|unit| unit.diagnostics.is_empty()));
    assert!(source("IsNullableKt").contains("null is T"));
    assert!(source("NoElseExhaustiveKt").contains("En.B -> \"Fail 1\""));
    assert!(source("A").contains("val a: Int = a"));
    assert!(source("I").contains("susp()"));
    assert!(!source("I").contains("COROUTINE_SUSPENDED"));
    assert!(source("Kt66017_inlineFromTheSameModuleKt").contains("as Number).toInt()"));
    assert!(source("InsideGenericLambdaKt").contains("return block("));
    assert!(units
        .iter()
        .all(|unit| !unit.source.contains("ExternalSyntheticLambda")));
}

#[test]
fn class_and_dex_share_typed_method_ir() {
    use abyssflower_lib::{
        ir::{BinOp, Exit, Expr, IrInstruction, MethodIr},
        ClassFile,
    };
    let class = ClassFile::parse(include_bytes!("android/AndroidFlow.class")).unwrap();
    let file = DexFile::parse(FLOW).unwrap();
    let analysis = file.analyze().unwrap();
    let data = file.members(0).unwrap();
    let graphs = |name: &str| {
        let jvm = class.methods.iter().find(|m| m.name == name).unwrap();
        let dex = data
            .methods()
            .find(|m| {
                file.view()
                    .method_signature(m.method_idx)
                    .unwrap()
                    .ends_with(&format!("->{name}{}", jvm.descriptor))
            })
            .unwrap();
        (
            MethodIr::from_jvm(&class, jvm).unwrap(),
            analysis.method_ir(dex).unwrap(),
        )
    };
    let (jvm, dex) = graphs("wide");
    assert_eq!(jvm, dex);
    let Exit::Return(Some(value)) = &jvm.block(1).exit else {
        panic!("missing wide return")
    };
    assert!(value.ty.is_wide());
    assert!(matches!(value.expr, Expr::BinOp(BinOp::Shl, _, _)));
    let (jvm, dex) = graphs("choose");
    assert_eq!(jvm.block(1), dex.block(1));
    for ir in [jvm, dex] {
        let [IrInstruction::Assign { target, .. }] = ir.block(2).instructions.as_slice() else {
            panic!("missing first definition")
        };
        assert!(
            matches!(ir.block(3).instructions.as_slice(),[IrInstruction::Assign{target:v,..}] if target.slot==v.slot)
        );
        assert!(
            matches!(&ir.block(4).exit,Exit::Return(Some(v)) if matches!(&v.expr,Expr::BinOp(BinOp::Mul,lhs,_) if matches!(lhs.as_ref(),Expr::LocalVar(v) if v.slot==target.slot)))
        );
    }
    let (jvm, dex) = graphs("divide");
    assert_eq!(jvm.handlers, dex.handlers);
    for ir in [jvm, dex] {
        let handler = &ir.handlers[0];
        assert!(matches!(
            ir.block(handler.start).instructions.as_slice(),
            [IrInstruction::Assign {
                value: Expr::BinOp(BinOp::Div, ..),
                ..
            }]
        ));
        assert!(matches!(
            ir.block(handler.target).exit,
            Exit::Return(Some(_))
        ));
    }
    let (jvm, dex) = graphs("table");
    // D8 is free to lay out switch arms in reverse order. Compare the values
    // selected by the keys including default, independent of physical labels.
    let arms = |ir: &MethodIr| {
        let Exit::Switch {
            cases,
            default,
            selector,
        } = &ir.block(1).exit
        else {
            panic!("missing switch")
        };
        (
            selector.clone(),
            cases
                .iter()
                .map(|(k, id)| (*k, ir.block(*id).clone()))
                .collect::<Vec<_>>(),
            ir.block(*default).clone(),
        )
    };
    assert_eq!(arms(&jvm), arms(&dex));
}

#[test]
fn both_backends_render_ir_without_a_code_attribute() {
    use abyssflower_lib::{
        classfile::attribute::Attribute, codegen::render_class,
        kotlin::body_writer::decompile_kotlin_body_with_bindings,
    };
    let file = DexFile::parse(FLOW).unwrap();
    let mut class = file.analyze().unwrap().lower_class(0).unwrap();
    for method in &mut class.methods {
        method
            .attributes
            .retain(|attr| !matches!(attr, Attribute::Code(_)));
    }
    let java = render_class(&class);
    assert!(java.contains("return value << shift;"), "{java}");
    assert!(java.contains("switch (key)"));
    let divide = java.split_once("int divide(").unwrap().1;
    assert!(divide.split_once("} catch").unwrap().0.contains("a / b"));
    for (method, params, expected) in [
        (
            "wide",
            vec!["bits".into(), "count".into()],
            "bits shl count",
        ),
        (
            "choose",
            vec!["flag".into(), "x".into(), "y".into()],
            "if (flag)",
        ),
        ("table", vec!["n".into()], "when (n)"),
        ("sum", vec!["limit".into()], "while ("),
        ("divide", vec!["x".into(), "y".into()], "x / y"),
    ] {
        let m = class.methods.iter().find(|m| m.name == method).unwrap();
        let body = decompile_kotlin_body_with_bindings(m, &class, 0, &params, None).unwrap();
        assert!(body.contains(expected), "{method}: {body}");
    }
}

const CONTAINER: &[u8] = include_bytes!("android/container.dex");
const COMPACT: &[u8] = include_bytes!("android/flow.cdex");

#[test]
fn dex041_shared_strings_and_logical_class_selection() {
    use abyssflower_lib::dex::DexFormat;
    let repo = DexRepository::parse(CONTAINER).unwrap();
    let [first, second] = repo.files() else {
        panic!("expected both logical headers")
    };
    assert_eq!(first.header().version(), 41);
    assert!(first.header().string_ids.off > first.header().file_size);
    assert_eq!(first.header().string_ids, second.header().string_ids);
    assert_eq!(
        second.format(),
        DexFormat::Container {
            header_offset: first.header().file_size,
            container_size: CONTAINER.len() as u32
        }
    );
    assert_eq!(repo.find("fixture.AndroidFlow").unwrap().dex_id, 0);
    assert_eq!(repo.find("LA;").unwrap().dex_id, 1);
    assert_eq!(
        repo.resolve_method("A", "getX", "()I").unwrap().unwrap().0,
        1
    );
    assert_eq!(
        first.smali(0).unwrap(),
        DexFile::parse(FLOW).unwrap().smali(0).unwrap()
    );
    let output = Decompiler::default().decompile_dex(CONTAINER).unwrap();
    assert_eq!(output.len(), 3);
    assert!(output.iter().any(|unit| unit
        .source
        .contains("data class A(val x: Int, val y: String)")));
    assert!(output
        .iter()
        .any(|unit| unit.source.contains("return value << shift;")));
    assert!(output.iter().all(|unit| unit.diagnostics.is_empty()));
    let selected = Decompiler::default()
        .decompile_android_class("tests/android/container.dex", "A")
        .unwrap();
    assert_eq!(selected.language, Lang::Kotlin);
    assert_eq!(selected.class_name, "A");
    assert!(DexFile::parse(CONTAINER).is_err()); // single-file API cannot lose later classes
}

#[test]
fn compact_matches_standard_code_metadata_handlers_and_debug() {
    use abyssflower_lib::dex::DexFormat;
    for (dex, compact) in [
        (FLOW, COMPACT),
        (DATA, include_bytes!("android/data.cdex").as_slice()),
        (
            include_bytes!("android/lambda.dex").as_slice(),
            include_bytes!("android/lambda.cdex").as_slice(),
        ),
    ] {
        let reference = DexFile::parse(dex).unwrap();
        let file = DexFile::parse(compact).unwrap();
        assert!(matches!(file.format(), DexFormat::Compact { .. }));
        assert_eq!(file.classes().len(), reference.classes().len());
        for class in file.classes() {
            assert_eq!(
                file.smali(class.index).unwrap(),
                reference.smali(class.index).unwrap()
            );
        }
        let decompiler = Decompiler::default();
        let sources = |bytes: &[u8]| {
            decompiler
                .decompile_dex(bytes)
                .unwrap()
                .into_iter()
                .map(|o| (o.class_name, o.language, o.source))
                .collect::<Vec<_>>()
        };
        assert_eq!(sources(compact), sources(dex));
    }
}

#[test]
fn compact_separate_data_and_apk_container_entries() {
    use std::{fs, io::Write};
    let dir = std::env::temp_dir().join(format!("abyssflower-format-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let main = dir.join("flow.cdex");
    let data = dir.join("shared.bin");
    let split = abyssflower_lib::dex::format::read_u32(COMPACT, 108).unwrap() as usize;
    fs::write(&main, &COMPACT[..split]).unwrap();
    fs::write(&data, &COMPACT[split..]).unwrap();
    let run = |limit: usize| {
        Command::new(env!("CARGO_BIN_EXE_abyssflower"))
            .arg(&main)
            .arg("--cdex-data")
            .arg(&data)
            .arg("--max-class-size")
            .arg(limit.to_string())
            .args(["--class", "fixture.AndroidFlow", "--smali"])
            .output()
            .unwrap()
    };
    let out = run(COMPACT.len());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8(out.stdout)
        .unwrap()
        .contains(".packed-switch"));
    assert!(!run(COMPACT.len() - 1).status.success());
    let path = dir.join("container.apk");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    for (name, buf) in [
        (
            "classes2.dex",
            include_bytes!("android/lambda.cdex").as_slice(),
        ),
        ("classes.dex", CONTAINER),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(buf).unwrap();
    }
    drop(zip.finish().unwrap());
    let repo = DexRepository::from_apk(&path, &Default::default()).unwrap();
    assert_eq!(repo.files().len(), 3);
    assert_eq!(repo.find("fixture.Lambda").unwrap().dex_id, 2);
    let normal = Decompiler::default().decompile_apk(&path).unwrap();
    assert_eq!(normal.len(), 4);
    let options = DecompileOptions {
        low_memory: true,
        ..Default::default()
    };
    let mapped = DexRepository::from_apk(&path, &options).unwrap();
    assert_eq!(
        mapped.files()[1].smali(0).unwrap(),
        repo.files()[1].smali(0).unwrap()
    );
    assert_eq!(
        mapped.files()[2].smali(0).unwrap(),
        repo.files()[2].smali(0).unwrap()
    );
    let paged = Decompiler::new(options).decompile_apk(&path).unwrap();
    assert_eq!(normal.len(), paged.len());
    for (left, right) in normal.iter().zip(paged.iter()) {
        assert_eq!(left.source, right.source);
        assert_eq!(left.diagnostics, right.diagnostics);
    }
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rejects_broken_logical_headers_and_compact_data_ranges() {
    let word = |buf: &[u8], at| abyssflower_lib::dex::format::read_u32(buf, at).unwrap() as usize;
    let second = word(CONTAINER, 32);
    for (bytes, pos, value) in [
        (CONTAINER, 32, 0),
        (CONTAINER, 36, 112),
        (CONTAINER, 112, 0),
        (CONTAINER, second + 116, 0),
        (CONTAINER, second + 32, u32::MAX),
        (CONTAINER, second + 60, 120),
        (COMPACT, 36, 112),
        (COMPACT, 104, u32::MAX),
        (COMPACT, 116, u32::MAX),
        (COMPACT, 120, u32::MAX),
        (COMPACT, 132, u32::MAX),
        (COMPACT, word(COMPACT, 60), u32::MAX),
    ] {
        let mut damaged = bytes.to_vec();
        damaged[pos..pos + 4].copy_from_slice(&value.to_le_bytes());
        assert!(
            DexRepository::parse(damaged).is_err(),
            "unexpected success at {pos}"
        );
    }
    for bytes in [CONTAINER, COMPACT] {
        assert!(DexRepository::parse(&bytes[..bytes.len() - 1]).is_err());
    }
    let mut bad = CONTAINER.to_vec();
    bad[second + 8] ^= 1;
    let files = DexFile::parse_all(bad).unwrap();
    assert!(files[1].analyze().is_err());
}
