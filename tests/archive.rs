//! End-to-end tests for the archive-mode splitter.
//!
//! These tests exercise the Rust pipeline only: splitting a module into
//! `primary.wasm + func_archive.bin`, then round-tripping the archive
//! bytes through `Archive::from_bytes` and decoding the per-function
//! bodies back. Runtime-side validation (actually instantiating micro
//! modules, hitting trampolines) lives in the TypeScript loader tests.

use wasm_split::{
    archive_builder::ArchiveOptions, split_archive_bytes, Archive, ColdSelector, ColdToHotPolicy,
    SplitConfig,
};

fn demo_wasm() -> Vec<u8> {
    let wat = include_str!("../examples/demo.wat");
    wat::parse_str(wat).expect("wat parses")
}

fn split_cfg() -> SplitConfig {
    SplitConfig {
        cold_functions: vec![
            ColdSelector::Name("cold_a".into()),
            ColdSelector::Name("cold_b".into()),
        ],
        // Archive mode does its own rewrite; cold_to_hot is only read by
        // the traditional secondary builder.
        cold_to_hot: ColdToHotPolicy::RewriteToIndirect,
        strip_custom_sections: false,
    }
}

#[test]
fn archive_split_produces_valid_manifest() {
    let wasm = demo_wasm();
    let result = split_archive_bytes(&wasm, &split_cfg(), ArchiveOptions::default())
        .expect("archive split");

    assert_eq!(result.manifest.split_functions.len(), 2);
    assert!(result.manifest.archive.function_count == 2);
    assert!(result.manifest.archive.raw_body_bytes > 0);
    assert!(result.manifest.per_function_brotli);
    assert_eq!(result.manifest.batch_size, 32);

    // table_size must cover every slot the archive touches.
    let max_slot = result
        .manifest
        .split_functions
        .iter()
        .map(|s| s.table_index)
        .max()
        .unwrap();
    assert!(result.manifest.table_size > max_slot);

    // Primary still parses as valid wasm.
    walrus::Module::from_buffer(&result.primary_wasm).expect("primary parses");
}

#[test]
fn archive_roundtrip_recovers_bodies() {
    let wasm = demo_wasm();
    let result = split_archive_bytes(&wasm, &split_cfg(), ArchiveOptions::default())
        .expect("archive split");

    let archive = Archive::from_bytes(&result.archive_bytes).expect("archive parses");
    assert_eq!(archive.entries.len(), 2);
    assert_eq!(archive.table_size, result.manifest.table_size);

    // Every entry's body must decompress successfully and be non-empty
    // (cold functions have real code; an empty body would be a bug).
    for entry in &archive.entries {
        let body = archive.read_body(entry).expect("decompress body");
        assert!(!body.is_empty(), "entry {} has empty body", entry.table_index);
        assert_eq!(body.len(), entry.body_uncompressed_size as usize);
    }

    // Both cold signatures are `(i32) -> i32` in demo.wat.
    for sig in &archive.compact_types {
        assert_eq!(sig.params, vec![0x7F], "cold fn should take one i32");
        assert_eq!(sig.results, vec![0x7F], "cold fn should return one i32");
    }

    // import_func_count should be zero for demo.wat: it has no function
    // imports (memory/table/globals get added as non-function imports by
    // the archive-ready secondary builder).
    assert_eq!(archive.import_func_count, 0);

    // Import section must import primary.table — the micro-module writes
    // its body into the shared table via an elem segment, so the table
    // absolutely must be one of the imports.
    let imports = &archive.import_section;
    let has_table_keyword = imports.windows(5).any(|w| w == b"table");
    assert!(has_table_keyword, "import section must contain 'table'");
}

#[test]
fn archive_without_compression_flag_skips_brotli() {
    let wasm = demo_wasm();
    let result = split_archive_bytes(
        &wasm,
        &split_cfg(),
        ArchiveOptions {
            per_function_brotli: false,
            brotli_quality: 6,
            batch_size: 0,
        },
    )
    .expect("archive split");

    let archive = Archive::from_bytes(&result.archive_bytes).expect("archive parses");
    assert_eq!(archive.flags, 0, "brotli flag must be off");
    assert_eq!(archive.batch_size, 0);

    // When not compressed, stored size == uncompressed size for every entry.
    for entry in &archive.entries {
        assert_eq!(
            entry.body_stored_size, entry.body_uncompressed_size,
            "uncompressed bodies must have stored == uncompressed",
        );
        let body = archive.read_body(entry).expect("read body");
        // Direct byte-for-byte match with the body blob slice.
        let raw = &archive.body_blob[entry.body_offset as usize
            ..(entry.body_offset + entry.body_stored_size) as usize];
        assert_eq!(body, raw);
    }
}

#[test]
fn archive_primary_keeps_waitglobal_import() {
    // The archive-mode primary must still import $__wasm_split_waitTableId
    // so stubs can `global.set` it before their call_indirect. The JS
    // host provides the same global to every trampoline micro-module so
    // slot-id propagation is consistent.
    let wasm = demo_wasm();
    let result = split_archive_bytes(&wasm, &split_cfg(), ArchiveOptions::default())
        .expect("archive split");

    let mut has_wait_global = false;
    let mut has_wait_fn = false;
    for payload in wasmparser::Parser::new(0).parse_all(&result.primary_wasm) {
        if let wasmparser::Payload::ImportSection(reader) =
            payload.expect("payload")
        {
            for imp in reader.into_imports() {
                let imp = imp.expect("import");
                if imp.module == "wasm_split" && imp.name == "__wasm_split_waitTableId" {
                    has_wait_global = true;
                }
                if imp.module == "wasm_split" && imp.name == "wait" {
                    has_wait_fn = true;
                }
            }
        }
    }
    assert!(has_wait_global, "archive primary must import waitTableId global");
    assert!(
        !has_wait_fn,
        "archive primary must NOT import the wait function (trampolines call it)",
    );
}
