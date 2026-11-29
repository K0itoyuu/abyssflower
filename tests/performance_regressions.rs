//! Structural and semantic regressions for the allocation and traversal paths.
use abyssflower_lib::cfg::{
    builder, BasicBlock, Cfg, DomTree, PostDomTree, ENTRY_BLOCK, EXIT_BLOCK,
};
use abyssflower_lib::classfile::attribute::{Attribute, CodeAttribute};
use abyssflower_lib::classfile::instruction::{decode, InsnKind, Instruction};
use abyssflower_lib::ir::stack_sim::{simulate_block_with_context, LocalScope, SimulationContext};
use abyssflower_lib::ir::{ConstValue, Expr};
use abyssflower_lib::{ClassFile, DecompileError, Decompiler};
use std::io::Write;

const JAVA: &[u8] = include_bytes!("java_classes/fixture/ControlFlowFixture.class");
const KOTLIN: &[u8] =
    include_bytes!("kotlin_classes/iterator_loop/Kt66017_inlineFromTheSameModuleKt.class");

fn code(bytes: &[u8]) -> CodeAttribute {
    CodeAttribute {
        max_stack: 3,
        max_locals: 3,
        instructions: decode(bytes).unwrap().into(),
        exception_table: vec![],
        attributes: vec![],
    }
}

#[test]
fn shared_instruction_views_preserve_the_original_when_normalized() {
    let original = code(&[0x03, 0xac]);
    let graph = builder::build(&original);
    let mut normalized = original.clone();
    normalized.instructions[0].opcode = 0x04;
    assert_eq!(original.instructions[0].opcode, 0x03);
    assert_eq!(graph.block(1).instructions[0].opcode, 0x03);
    assert_eq!(normalized.instructions[0].opcode, 0x04);
}

#[test]
fn traversals_handle_long_methods_without_native_recursion() {
    let count = 10_000;
    let mut blocks = Vec::new();
    for id in 0..=count {
        let mut block = BasicBlock::new(id, vec![]);
        block.preds = if id == ENTRY_BLOCK {
            vec![]
        } else {
            vec![id - 1]
        };
        block.succs = vec![if id == count { EXIT_BLOCK } else { id + 1 }];
        blocks.push(block);
    }
    let mut exit = BasicBlock::synthetic(EXIT_BLOCK);
    exit.preds = vec![count];
    blocks.push(exit);
    let graph = Cfg {
        blocks,
        exception_ranges: vec![],
    };
    assert_eq!(graph.rpo().len(), count as usize + 2);
    assert!(DomTree::compute(&graph).dominates(1, count));
    assert!(PostDomTree::compute(&graph).post_dominates(count, 1));
}

#[test]
fn floating_point_ir_identity_is_reflexive_and_preserves_jvm_bits() {
    let nan = ConstValue::Double(f64::from_bits(0x7ff8_0000_0000_0001));
    assert_eq!(nan, nan.clone());
    assert_ne!(
        nan,
        ConstValue::Double(f64::from_bits(0x7ff8_0000_0000_0002))
    );
    assert_ne!(ConstValue::Float(0.0), ConstValue::Float(-0.0));
}

#[test]
fn nested_scope_ranges_restore_names_and_clear_gaps() {
    let class = ClassFile::parse(JAVA).unwrap();
    let scopes = [
        LocalScope {
            slot: 1,
            name: "outer".into(),
            start_pc: 0,
            end_pc: 20,
        },
        LocalScope {
            slot: 1,
            name: "inner".into(),
            start_pc: 5,
            end_pc: 8,
        },
        LocalScope {
            slot: 2,
            name: "future".into(),
            start_pc: 10,
            end_pc: 20,
        },
    ];
    let names = [(2, "future".into())];
    let context = SimulationContext {
        is_static: true,
        this_class: "Test",
        local_names: &names,
        local_scopes: &scopes,
        local_types: &[],
        return_type: None,
        concat_recipes: &Default::default(),
        lambda_bootstrap: &Default::default(),
        stack_temporaries: &Default::default(),
    };
    let instructions =
        [(0, 2), (1, 1), (6, 1), (9, 1), (10, 2), (21, 1)].map(|(offset, index)| Instruction {
            offset,
            opcode: 0x15,
            wide: false,
            kind: InsnKind::LocalVar { index },
        });
    let result = simulate_block_with_context(&instructions, &class.constant_pool, vec![], &context);
    let actual = result
        .stack_out
        .iter()
        .map(|value| match &value.expr {
            Expr::LocalVar(local) => local.name.as_deref(),
            _ => panic!("expected a local load"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        [
            None,
            Some("outer"),
            Some("inner"),
            Some("outer"),
            Some("future"),
            None
        ]
    );
}

#[test]
fn consecutive_value_joins_produce_linear_source() {
    let class = ClassFile::parse(KOTLIN).unwrap();
    let mut method = class
        .methods
        .iter()
        .find(|method| method.name == "box")
        .unwrap()
        .clone();
    method.descriptor = "()I".into();
    let mut bytes = vec![0x03];
    for _ in 0..24 {
        bytes.extend([0x03, 0x99, 0, 7, 0x04, 0xa7, 0, 4, 0x05, 0x60]);
    }
    bytes.push(0xac);
    method.attributes = vec![Attribute::Code(code(&bytes))];
    let source =
        abyssflower_lib::kotlin::body_writer::decompile_kotlin_body(&method, &class, 0).unwrap();
    assert!(source.starts_with("return "), "{source}");
    assert_eq!(source.matches("else").count(), 24, "{source}");
    assert!(
        source.len() < 4_000,
        "shared continuations expanded: {} bytes",
        source.len()
    );
    assert!(!source.contains("opaque"), "{source}");
}

#[test]
fn equal_branch_results_preserve_a_condition_that_can_throw() {
    use abyssflower_lib::classfile::constant_pool::CpEntry;
    let class = ClassFile::parse(KOTLIN).unwrap();
    let mut method = class
        .methods
        .iter()
        .find(|method| method.name == "box")
        .unwrap()
        .clone();
    method.descriptor = "(I)Ljava/lang/String;".into();
    let constant = (1..class.constant_pool.len() as u16).find(|index| matches!(class.constant_pool.get(*index), Ok(CpEntry::String(value)) if value.as_ref() == "OK")).unwrap();
    let mut bytes = vec![0x1a, 0x03, 0x6c, 0x99, 0, 7, 0x00, 0xa7, 0, 4, 0x00];
    bytes.extend([0x13, (constant >> 8) as u8, constant as u8, 0xb0]);
    method.attributes = vec![Attribute::Code(code(&bytes))];
    let source = abyssflower_lib::kotlin::body_writer::decompile_kotlin_body_with_bindings(
        &method,
        &class,
        0,
        &["value".into()],
        None,
    )
    .unwrap();
    assert_eq!(source.matches("value / 0").count(), 1, "{source}");
}

struct Archive(std::path::PathBuf);

impl Archive {
    fn new<B: AsRef<[u8]>>(name: &str, entries: impl IntoIterator<Item = (String, B)>) -> Self {
        let path = std::env::temp_dir().join(format!(
            "abyssflower-{name}-{}-{}.jar",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for (name, bytes) in entries {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(bytes.as_ref()).unwrap();
        }
        writer.finish().unwrap();
        Self(path)
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0).unwrap();
    }
}

#[test]
fn parallel_archive_readers_emit_complete_independent_entries() {
    const OTHER: &[u8] = include_bytes!("java_classes/fixture/WriterEdgeFixture.class");
    let archive = Archive::new(
        "parallel",
        (0..96).map(|index| {
            (
                format!("{index}.class"),
                if index % 2 == 0 { JAVA } else { OTHER },
            )
        }),
    );
    let decompiler = Decompiler::default();
    let expected = [
        decompiler.decompile_bytes(JAVA).unwrap(),
        decompiler.decompile_bytes(OTHER).unwrap(),
    ];
    let mut count = 0;
    decompiler
        .decompile_jar_into(&archive.0, |output| {
            assert_eq!(output.source, expected[count % 2].source);
            assert_eq!(output.class_name, expected[count % 2].class_name);
            count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(count, 96);
}

#[test]
fn sink_error_stops_archive_emission() {
    let archive = Archive::new(
        "stop",
        (0..96).map(|index| (format!("{index}.class"), JAVA)),
    );
    let mut count = 0;
    let result = Decompiler::default().decompile_jar_into(&archive.0, |_| {
        count += 1;
        Err(std::io::Error::other("sink stopped").into())
    });
    assert_eq!(count, 1);
    assert!(
        matches!(result, Err(DecompileError::Io(error)) if error.to_string() == "sink stopped")
    );
}

#[test]
fn kotlin_companions_remain_grouped_across_archive_batches() {
    let mut entries = vec![(
        "A.class".into(),
        include_bytes!("kotlin_classes/companion/A.class").as_slice(),
    )];
    entries.extend((0..40).map(|index| (format!("java/{index}.class"), JAVA)));
    entries.push((
        "A$Companion.class".into(),
        include_bytes!("kotlin_classes/companion/A$Companion.class").as_slice(),
    ));
    let archive = Archive::new("companions", entries);
    let mut kotlin = Vec::new();
    Decompiler::default()
        .decompile_jar_into(&archive.0, |output| {
            if output.language == abyssflower_lib::DecompileLanguage::Kotlin {
                kotlin.push(output);
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(kotlin.len(), 1);
    assert!(
        kotlin[0].source.contains("companion object"),
        "{}",
        kotlin[0].source
    );
}

#[test]
fn synthetic_implementation_without_metadata_keeps_java_diagnostics() {
    use abyssflower_lib::classfile::{constant_pool::ConstantPool, cursor::Cursor};
    let mut cursor = Cursor::new(JAVA);
    cursor.read_u32().unwrap();
    cursor.read_u32().unwrap();
    ConstantPool::parse(&mut cursor).unwrap();
    let flags = cursor.position();
    let mut bytes = JAVA.to_vec();
    bytes[flags] |= 0x10; // ACC_SYNTHETIC; SourceFile is still a Java filename.
    let expected = Decompiler::default().decompile_bytes(&bytes).unwrap();
    let archive = Archive::new("synthetic", [("Helper.class".into(), bytes)]);
    let outputs = Decompiler::default().decompile_jar(&archive.0).unwrap();
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].source, expected.source);
    assert_eq!(outputs[0].diagnostics, expected.diagnostics);
}
