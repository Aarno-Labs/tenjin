use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
use toml_edit::{DocumentMut, Item, Table, value};

use xj_improve_synsub::{Depth, Rewriter, collect_workspace_files};

#[derive(Parser)]
#[command(
    name = "xj-improve-synsub",
    about = "Rewrite Rust source code using `syn`-based substitution rules"
)]
struct Args {
    /// Root directory of the workspace to be rewritten
    workspace_root: PathBuf,

    /// Maximum rewriting depth (omit for unlimited).
    #[arg(long)]
    depth: Option<u32>,

    /// Keep C time calls at the raw C ABI (for translation validation).
    #[arg(long)]
    ctime_abi_only: bool,

    /// Write results back to the source files instead of stdout.
    #[arg(long)]
    modify_in_place: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let mut crates = collect_workspace_files(&args.workspace_root)?;
    let mut rw = Rewriter::new();
    rw.enable_ctime(!args.ctime_abi_only);

    rw.add_expr_rewrite(Rewriter::rewrite_errno_access);
    rw.add_expr_rewrite(Rewriter::rewrite_cio_buffers);
    rw.add_expr_rewrite(Rewriter::rewrite_cio_destination);
    rw.add_expr_rewrite(Rewriter::rewrite_cstr_from_ptr_of_zstr);
    rw.add_macro_rewrite(Rewriter::rewrite_c_printf_safe);
    rw.add_macro_rewrite(Rewriter::rewrite_byte_view_macro_literals);
    rw.add_expr_rewrite(Rewriter::rewrite_atomic_initialization);
    rw.add_expr_rewrite(Rewriter::rewrite_atomic_intrinsic);
    rw.add_expr_rewrite(Rewriter::rewrite_null_pointer_offsetof);
    rw.add_expr_rewrite(Rewriter::rewrite_isatty_standard_stream);
    rw.add_expr_rewrite(Rewriter::rewrite_print_byte);
    //rw.add_expr_rewrite(Rewriter::rewrite_strstr);
    rw.add_expr_rewrite(Rewriter::rewrite_decayed_array_subscript);
    rw.add_expr_rewrite(Rewriter::rewrite_usize_array_subscript_literal);
    rw.add_expr_rewrite(Rewriter::rewrite_decayed_array_deref);
    rw.add_expr_rewrite(Rewriter::rewrite_strlen_of_zstr);
    rw.add_expr_rewrite(Rewriter::rewrite_strlen_of_slice);
    rw.add_expr_rewrite(Rewriter::rewrite_atone_of_slice);
    rw.add_expr_rewrite(Rewriter::rewrite_scanf_variants);
    rw.add_expr_rewrite(Rewriter::rewrite_usleep);
    rw.add_expr_rewrite(Rewriter::rewrite_overflowing_integer_arithmetic_as_float);
    rw.add_expr_rewrite(Rewriter::strip_as_c_float_of_int_literals);
    rw.add_expr_rewrite(Rewriter::rewrite_cstr_ctor_over_if);
    rw.add_expr_rewrite(Rewriter::rewrite_memset_on_slice_or_array);
    rw.add_expr_rewrite(Rewriter::rewrite_memcmp_float_comparison);
    rw.add_expr_rewrite(Rewriter::rewrite_strcmp_zstr_eq_literal);
    rw.add_expr_rewrite(Rewriter::rewrite_byte_view_calls);
    rw.add_expr_rewrite(Rewriter::rewrite_libm_call_to_cmath);
    rw.add_expr_rewrite(Rewriter::rewrite_isinf_isnan_comparisons);
    rw.add_expr_rewrite(Rewriter::rewrite_stat_of_zstring);
    rw.add_expr_rewrite(Rewriter::rewrite_str_from_ptr_of_zstr);
    rw.add_expr_rewrite(Rewriter::rewrite_casted_literal_comparison);
    rw.add_expr_rewrite(Rewriter::rewrite_bool_cast_nonzero);
    rw.add_expr_rewrite(Rewriter::rewrite_u8_char_comparison);
    rw.add_expr_rewrite(Rewriter::rewrite_decayed_array_redundant_borrow);

    rw.add_stmt_rewrite(Rewriter::rewrite_stmt_outer_parens);
    rw.add_stmt_rewrite(Rewriter::rewrite_stmt_fprintf_stderr);
    rw.add_stmt_rewrite(Rewriter::rewrite_stmt_print_byte);
    rw.add_stmt_rewrite(Rewriter::rewrite_local);
    rw.add_stmt_rewrite(Rewriter::rewrite_string_pop_trailing_nul);
    rw.add_stmt_rewrite(Rewriter::rewrite_zstring_local_init);

    let depth = match args.depth {
        Some(n) => Depth::Limited(n),
        None => Depth::Unlimited,
    };

    for (crate_root, files) in crates.iter_mut() {
        rw.rewrite_crate(files, depth);
        let deps = rw.take_deps();
        if deps.is_empty() {
            continue;
        }
        let manifest_path = find_manifest_path(&crate_root.src_path)?;
        add_deps_to_manifest(&manifest_path, &deps)?;
    }

    for (_crate_root, files) in crates {
        for (path, file) in files {
            let code = prettyplease::unparse(&file);
            if args.modify_in_place {
                fs::write(&path, &code)?;
                eprintln!("synsub overwrote {}", path.display());
            } else {
                println!("// {}", path.display());
                println!("{code}");
            }
        }
    }

    Ok(())
}

fn add_deps_to_manifest(
    manifest_path: &Path,
    deps: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let mut manifest: DocumentMut = fs::read_to_string(manifest_path)
        .with_context(|| format!("reading {}", manifest_path.display()))?
        .parse()
        .with_context(|| format!("parsing {}", manifest_path.display()))?;

    let deps_item = manifest
        .entry("dependencies")
        .or_insert(Item::Table(Table::new()));
    let Some(deps_table) = deps_item.as_table_like_mut() else {
        bail!(
            "[dependencies] in {} is not a table",
            manifest_path.display()
        );
    };

    let mut changed = false;
    for dep in deps {
        if !deps_table.contains_key(dep) {
            deps_table.insert(dep, value(dep_version(dep)));
            changed = true;
        } else if dep == "xj_ctime" {
            let existing = deps_table.get_mut(dep).expect("existing dependency");
            if existing.as_str().is_some_and(|version| version != "0.2.0") {
                *existing = value("0.2.0");
                changed = true;
            } else if let Some(table) = existing.as_table_like_mut() {
                if table
                    .get("version")
                    .and_then(Item::as_str)
                    .is_some_and(|version| version != "0.2.0")
                {
                    table.insert("version", value("0.2.0"));
                    changed = true;
                }
            }
        }
    }

    if changed {
        fs::write(manifest_path, manifest.to_string())
            .with_context(|| format!("writing {}", manifest_path.display()))?;
        eprintln!("updated {}", manifest_path.display());
    }

    Ok(())
}

fn dep_version(crate_name: &str) -> &'static str {
    match crate_name {
        "xj_ctime" => "0.2.0",
        "xj_cio" => "0.1.1",
        "xj_cstat" | "xj_cfmt" | "xj_bytes" => "0.1.0",
        "xj_cstr" => "0.1.4",
        "xj_atone" => "0.1.1",
        "errno" => "0.3.14",
        "xj_scanf" => "0.3.0",
        "atty" => "0.2.14",
        "bytemuck" => "1.25.0",
        "xj_cmath" => "0.1.1",
        _ => "*",
    }
}

fn find_manifest_path(crate_root: &Path) -> Result<PathBuf> {
    let start = crate_root
        .canonicalize()
        .with_context(|| format!("canonicalising {}", crate_root.display()))?;

    let mut dir = if start.is_file() {
        start.parent().map(Path::to_path_buf)
    } else {
        Some(start)
    };

    while let Some(path) = dir {
        let manifest = path.join("Cargo.toml");
        if manifest.is_file() {
            return Ok(manifest);
        }
        dir = path.parent().map(Path::to_path_buf);
    }

    bail!("could not find Cargo.toml for {}", crate_root.display())
}
