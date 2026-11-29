//! Run with `cargo bench --bench performance --no-default-features`.
//! Both revisions use the same counting allocator. Timed samples include its
//! live-byte accounting; peak and allocation counts use a separate invocation.
//! Heap bytes exclude thread stacks, allocator overhead, and process RSS.
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use abyssflower_lib::cfg::{builder, DomTree};
use abyssflower_lib::classfile::attribute::{Attribute, CodeAttribute};
use abyssflower_lib::classfile::instruction::decode;
use abyssflower_lib::ir::stack_sim::{simulate_block_with_context, LocalScope, SimulationContext};
use abyssflower_lib::kotlin::body_writer::decompile_kotlin_body;
use abyssflower_lib::{ClassFile, Decompiler};

struct MeasuredAllocator;
static MEASURING: AtomicBool = AtomicBool::new(false);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn allocated(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    if MEASURING.load(Ordering::Relaxed) {
        PEAK.fetch_max(live, Ordering::Relaxed);
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for MeasuredAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc(layout);
        if !pointer.is_null() {
            allocated(layout.size());
        }
        pointer
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc_zeroed(layout);
        if !pointer.is_null() {
            allocated(layout.size());
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(pointer, layout);
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let next = System.realloc(pointer, layout, size);
        if !next.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            allocated(size);
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: MeasuredAllocator = MeasuredAllocator;

fn measure(name: &str, repetitions: usize, mut operation: impl FnMut() -> usize) {
    black_box(operation());
    let mut samples = Vec::with_capacity(7);
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..repetitions {
            black_box(operation());
        }
        samples.push(start.elapsed().as_nanos() / repetitions as u128);
    }
    samples.sort_unstable();
    let initial = LIVE.load(Ordering::Relaxed);
    PEAK.store(initial, Ordering::Relaxed);
    ALLOCATIONS.store(0, Ordering::Relaxed);
    MEASURING.store(true, Ordering::Relaxed);
    let output = black_box(operation());
    MEASURING.store(false, Ordering::Relaxed);
    println!(
        "{{\"case\":\"{name}\",\"median_ns\":{},\"peak_heap_bytes\":{},\"allocations\":{},\"output_bytes\":{output}}}",
        samples[3], PEAK.load(Ordering::Relaxed).saturating_sub(initial), ALLOCATIONS.load(Ordering::Relaxed)
    );
}

fn class_paths(root: &Path, paths: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            class_paths(&path, paths);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "class")
        {
            paths.push(path);
        }
    }
}

fn code(bytes: &[u8]) -> CodeAttribute {
    CodeAttribute {
        max_stack: 2,
        max_locals: 128,
        instructions: decode(bytes).unwrap().into(),
        exception_table: vec![],
        attributes: vec![],
    }
}

fn main() {
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build_global()
        .unwrap();
    let mut paths = Vec::new();
    class_paths(Path::new("tests/kotlin_classes"), &mut paths);
    paths.sort();
    let classes = paths
        .iter()
        .map(|path| ClassFile::parse(&std::fs::read(path).unwrap()).unwrap())
        .collect::<Vec<_>>();
    let decompiler = Decompiler::default();
    measure("kotlin_corpus", 4, || {
        classes
            .iter()
            .map(|class| decompiler.decompile_class(class).unwrap().source.len())
            .sum()
    });

    let mut branches = [0x03, 0x99, 0, 7, 0x00, 0xa7, 0, 4, 0x00].repeat(256);
    branches.push(0xb1);
    let branch_code = code(&branches);
    measure("cfg_256_diamonds", 10, || {
        let graph = builder::build(&branch_code);
        black_box(DomTree::compute(&graph)).rpo.len()
    });

    let scope_code = code(&vec![0x00; 2_000]);
    let scopes = (0..96)
        .map(|slot| LocalScope {
            slot,
            name: format!("local{slot}"),
            start_pc: 0,
            end_pc: 2_001,
        })
        .collect::<Vec<_>>();
    let empty = std::collections::HashMap::new();
    let context = SimulationContext {
        is_static: true,
        this_class: &classes[0].this_class,
        local_names: &[],
        local_scopes: &scopes,
        local_types: &[],
        return_type: None,
        concat_recipes: &empty,
        lambda_bootstrap: &std::collections::HashMap::new(),
        stack_temporaries: &std::collections::HashMap::new(),
    };
    measure("simulate_2000_instructions_96_scopes", 2, || {
        simulate_block_with_context(
            &scope_code.instructions,
            &classes[0].constant_pool,
            vec![],
            &context,
        )
        .stmts
        .len()
    });

    let class = ClassFile::parse(
        &std::fs::read(
            "tests/kotlin_classes/iterator_loop/Kt66017_inlineFromTheSameModuleKt.class",
        )
        .unwrap(),
    )
    .unwrap();
    let mut method = class
        .methods
        .iter()
        .find(|method| method.name == "box")
        .unwrap()
        .clone();
    let mut diamond_bytes = [0x03, 0x99, 0, 7, 0x00, 0xa7, 0, 4, 0x00].repeat(9);
    diamond_bytes.extend([0x01, 0xb0]);
    method.attributes = vec![Attribute::Code(code(&diamond_bytes))];
    measure("kotlin_9_shared_diamonds", 2, || {
        decompile_kotlin_body(&method, &class, 0).unwrap().len()
    });

    measure("kotlin_directory", 2, || {
        decompiler
            .decompile_directory("tests/kotlin_classes")
            .unwrap()
            .iter()
            .map(|output| output.source.len())
            .sum()
    });
    if let Some(path) = std::env::var_os("ABYSSFLOWER_BENCH_JAR") {
        measure("archive", 1, || {
            decompiler
                .decompile_jar(PathBuf::from(&path))
                .unwrap()
                .iter()
                .map(|output| output.source.len())
                .sum()
        });
    }
}
