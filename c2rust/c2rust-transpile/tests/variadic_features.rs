mod common;

use c2rust_rust_tools::RustEdition;
use std::{fs, process::Command};

fn check_feature(source: &str, expected: bool) {
    for &edition in RustEdition::ALL {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.c");
        fs::write(&input, format!("#include <stdarg.h>\n{source}")).unwrap();
        let translated = dir.path().join("translated");
        let mut config = common::config(edition, serde_json::json!({}));
        config.output_dir = Some(translated.clone());
        config.emit_modules = true;
        config.emit_build_files = true;
        let (_commands_dir, commands) = c2rust_transpile::create_temp_compile_commands(&[input]);
        c2rust_transpile::transpile(config, &commands, &[]);

        let root = fs::read_to_string(translated.join("lib.rs")).unwrap();
        let module = fs::read_to_string(translated.join("src/input.rs")).unwrap();
        assert_eq!(
            module.contains("::core::ffi::VaList"),
            expected,
            "edition {edition}, source {source}:\n{module}"
        );
        assert_eq!(
            root.contains("#![feature(c_variadic)]"),
            expected,
            "edition {edition}, source {source}:\n{root}"
        );

        // Compile the generated crate root, using the toolchain pinned for
        // this edition. No variadic function definition can mask a missing gate.
        let output = Command::new("rustc")
            .args([
                edition.toolchain(),
                "--edition",
                edition.as_str(),
                "--crate-type=lib",
                "--emit=metadata",
                "-Awarnings",
            ])
            .arg(translated.join("lib.rs"))
            .arg("-o")
            .arg(dir.path().join("output.rmeta"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "edition {edition}, source {source}:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn callback_signatures_enable_c_variadic() {
    // Like sqlite3_api_routines in sqlite3ext.h: va_list appears only in
    // function pointer signatures, with no variadic function definitions.
    check_feature(
        "struct api { char *(*vmprintf)(const char *, va_list); }; struct api *api;",
        true,
    );
}

#[test]
fn function_parameters_enable_c_variadic() {
    check_feature("int consume(va_list args) { return 0; }", true);
}

#[test]
fn pointer_parameters_enable_c_variadic() {
    check_feature("int consume(va_list *args) { return 0; }", true);
}

#[test]
fn record_fields_enable_c_variadic() {
    check_feature(
        "struct holder { va_list args; }; struct holder *holder;",
        true,
    );
}

#[test]
fn local_variables_enable_c_variadic() {
    check_feature("void local(void) { va_list args; }", true);
}

#[test]
fn unused_va_list_typedef_does_not_enable_c_variadic() {
    check_feature("int ordinary(int n) { return n; }", false);
}
