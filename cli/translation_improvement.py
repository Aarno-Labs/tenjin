import os
import re
import json

import time
import shutil
import tempfile
from pathlib import Path
from typing import Callable
from subprocess import CompletedProcess

import repo_root
from tenj_types import ResolvedPath

import click

import ingest_tracking
import hermetic
from speculative_rewriters import (
    CondensedSpanGraph,
    ExplicitSpan,
    SpeculativeFileRewriter,
    SpeculativeSpansEraser,
)
import cargo_workspace_helpers
import static_measurements_rust


def run_built_workspace_binary(
    root: Path,
    workspace_dir: str,
    binary_name: str,
    args: list[str],
    dir: Path,
    *,
    env_ext: dict[str, str | bytes] | None = None,
) -> CompletedProcess:
    default_profile = "debug" if binary_name != "xj-improve-lift-call-args" else "release"
    target_subdir = os.environ.get("XJ_BUILD_RS_PROFILE", default_profile)
    return hermetic.run(
        [binary_name, *args, dir],
        cwd=dir,
        env_ext={
            **(env_ext or {}),
            "PATH": os.pathsep.join([
                str(root / workspace_dir / "target" / target_subdir),
                os.environ["PATH"],
            ]),
        },
    )


def run_ast_grep_rewrite(dir: Path, pattern: str, rewrite: str) -> CompletedProcess:
    cp = hermetic.run(
        [
            hermetic.xj_ast_grep_exe(repo_root.localdir()),
            "-p",
            pattern,
            "--rewrite",
            rewrite,
            "--update-all",
            "-l",
            "rs",
            dir,
        ],
        cwd=dir,
        capture_output=True,
        check=False,
    )
    if cp.returncode != 0:
        stderr = cp.stderr.decode("utf-8")
        if not stderr:
            # Treat pattern-not-found as success, not failure.
            cp.returncode = 0
        else:
            # If the pattern is not found, ast-grep will return 1
            # without printing anything to stderr. So if we do see
            # output, something is amiss; print it and fail loudly.
            click.echo(stderr, err=True)
            click.echo("TENJIN WARNING: ast-grep rewrite failed for pattern: " + pattern, err=True)
            click.echo(cp.stdout.decode("utf-8"), err=True)
            cp.check_returncode()
    return cp


PRINT_MACRO_REWRITES = (
    ("println!($$$ARGS)", "xj_astgrep_println($$$ARGS)"),
    ("print!($$$ARGS)", "xj_astgrep_print($$$ARGS)"),
    ("eprintln!($$$ARGS)", "xj_astgrep_eprintln($$$ARGS)"),
    ("eprint!($$$ARGS)", "xj_astgrep_eprint($$$ARGS)"),
    ("::xj_cio::printf!($$$ARGS)", "xj_astgrep_printf($$$ARGS)"),
    ("::xj_cio::fprintf!($$$ARGS)", "xj_astgrep_fprintf($$$ARGS)"),
    ("::xj_cio::sprintf!($$$ARGS)", "xj_astgrep_sprintf($$$ARGS)"),
    ("::xj_cio::snprintf!($$$ARGS)", "xj_astgrep_snprintf($$$ARGS)"),
    ("::xj_cio::printf_raw!($$$ARGS)", "xj_astgrep_printf_raw($$$ARGS)"),
    ("::xj_cio::fprintf_raw!($$$ARGS)", "xj_astgrep_fprintf_raw($$$ARGS)"),
    ("::xj_cio::sprintf_raw!($$$ARGS)", "xj_astgrep_sprintf_raw($$$ARGS)"),
    ("::xj_cio::snprintf_raw!($$$ARGS)", "xj_astgrep_snprintf_raw($$$ARGS)"),
    ("::xj_cio::sprintf_unchecked!($$$ARGS)", "xj_astgrep_sprintf_unchecked($$$ARGS)"),
    ("::xj_cio::snprintf_unchecked!($$$ARGS)", "xj_astgrep_snprintf_unchecked($$$ARGS)"),
    ("::xj_cio::cprintf!($$$ARGS)", "xj_astgrep_cprintf($$$ARGS)"),
    ("::xj_cio::ceprintf!($$$ARGS)", "xj_astgrep_ceprintf($$$ARGS)"),
    ("::xj_cio::cfprintf!($$$ARGS)", "xj_astgrep_cfprintf($$$ARGS)"),
    ("::xj_cfmt::cemit!($$$ARGS)", "xj_astgrep_cemit($$$ARGS)"),
    ("::xj_cfmt::cwrite!($$$ARGS)", "xj_astgrep_cwrite($$$ARGS)"),
    ("::xj_cfmt::csnprintf!($$$ARGS)", "xj_astgrep_csnprintf($$$ARGS)"),
)


def rewrite_print_macros_as_calls(dir: Path) -> None:
    for pattern, rewrite in PRINT_MACRO_REWRITES:
        run_ast_grep_rewrite(dir, pattern, rewrite)


def restore_print_macros(dir: Path) -> None:
    for macro, call in PRINT_MACRO_REWRITES:
        run_ast_grep_rewrite(dir, call, macro)


def run_improve_synsub(root: Path, args: list[str], dir: Path) -> CompletedProcess:
    # Direct indexing of arrays takes an unnecessary detour through unsafe pointers
    run_ast_grep_rewrite(
        dir,
        "(*$BASE.as_mut_ptr().offset($IDX as isize))",
        "($BASE[$IDX as usize])",
    )

    return run_built_workspace_binary(
        root,
        "xj-improve-synsub",
        "xj-improve-synsub",
        args,
        dir,
    )


def run_improve_lift_call_args(root: Path, args: list[str], dir: Path) -> CompletedProcess:
    # rust-analyzer's surface syntax treats macro args as opaque token trees,
    # so calls nested within print macro arguments would be invisible to this
    # pass. We temporarily rewrite invocation sites to look like function calls
    # with expression arguments.
    #
    # This produces, as an ephemeral intermediate state, code that does not
    # type check, but the lifted calls within the arguments can still be analyzed.
    # Match the subsequent translated-code Cargo check so rust-analyzer's
    # dependency builds can be reused rather than rebuilt with different flags.
    rustflags = os.environ.get("RUSTFLAGS_FOR_TRANSLATED_CODE", "")
    try:
        rewrite_print_macros_as_calls(dir)
        lift_cp = run_built_workspace_binary(
            root,
            "xj-improve-lift-call-args",
            "xj-improve-lift-call-args",
            args,
            dir,
            env_ext={
                "RUSTFLAGS": rustflags,
                **hermetic.cargo_encoded_rustflags_env_ext(dir, rustflags),
            },
        )
    finally:
        restore_print_macros(dir)

    return lift_cp


def quiet_cargo(args: list[str], cwd: Path, env_ext=None) -> CompletedProcess:
    cp = hermetic.run_cargo_on_translated_code(
        args, cwd=cwd, check=False, capture_output=True, env_ext=env_ext
    )
    if cp.returncode != 0:
        click.echo(
            f"TENJIN: cargo invocation failed in {cwd.as_posix()}:\n\t" + " ".join(args), err=True
        )
        click.echo("TENJIN: stderr was:\n" + cp.stderr.decode(), err=True)
        cp.check_returncode()
    return cp


def get_multitool_toolchain(root: Path) -> str:
    return hermetic.get_toolchain_for_directory(root / "xj-improve-multitool")


def run_improve_multitool(root: Path, tool: str, args: list[str], dir: Path) -> CompletedProcess:
    # External Cargo tools need not be installed to be used, they only need to be on the PATH.
    # Since rustc plugins like xj-improve-multitool are tied to a specific toolchain,
    # it's not ideal to install them globally.
    # We could unconditionally `cargo install` into the _local/bin directory,
    # but it's a bit faster to just build & run from `target`.
    target_subdir = os.environ.get("XJ_BUILD_RS_PROFILE", "debug")
    return quiet_cargo(
        [
            hermetic.tenjin_multitool_toolchain_specifier(),  # don't use the toolchain for generated Rust!
            "xj-improve-multitool",
            "--tool",
            tool,
            *args,
        ],
        cwd=dir,
        env_ext={
            "PATH": os.pathsep.join([
                str(root / "xj-improve-multitool" / "target" / target_subdir),
                os.environ["PATH"],
            ]),
        },
    )


def run_un_unsafe_improvement(root: Path, dir: Path):
    """Remove unnecessary ``unsafe`` function markers across the program.

    All candidate markers are erased together.  Cargo diagnostics then tell us
    which functions really need their marker: E0133 points into a function that
    performs an unsafe operation, and E0053 identifies an implementation method
    whose safety does not match its trait.  Restoring a callee can make a caller
    newly require ``unsafe``, so checks continue until the workspace is clean.
    """

    if os.environ.get("XJ_SKIP_UNUNSAFE", "0") == "1":
        click.echo("TENJIN NOTE: skipping un-unsafe improvement as XJ_SKIP_UNUNSAFE=1")
        return

    def hacky_rewrite_fn_range(path: Path, lo: int, hi: int, replacement: bytes):
        """Rewrite a range in a file to a replacement string."""
        with path.open("rb+") as f:
            content = f.read()
            assert (hi - lo) == len(replacement)
            content = content[:lo] + replacement + content[hi:]
            f.seek(0)
            f.write(content)
            f.truncate()

    def find_unsafe_span_for_fn_sig(
        cacg: CondensedSpanGraph, fnspan: ExplicitSpan
    ) -> ExplicitSpan | None:
        relpath = cacg.files[fnspan.fileid]
        filepath = Path(dir / relpath)
        assert filepath.is_file(), "Expected a file at the path: " + str(filepath)
        # We need to read as bytes because the offsets will be wrong if the file
        # contains any non-ASCII UTF-8 characters.
        contents = filepath.read_bytes()
        snippet = contents[fnspan.lo : fnspan.hi]
        assert fnspan.hi > fnspan.lo, "Expected a non-empty span: " + str(fnspan)
        assert len(snippet) > 0, "Expected a non-empty snippet: " + snippet.decode(
            "utf-8", errors="replace"
        )

        if snippet.startswith(b"fn") or snippet.startswith(b"\nfn"):
            # Can't be unsafe!
            return None

        fnidx = snippet.find(b" fn ")
        if fnidx == -1:
            print(
                "WARNING: no fn signature found in span",
                fnspan,
                "in file",
                cacg.files[fnspan.fileid],
                "with snippet:",
                snippet,
                "\n\t\t\tlen snippet:",
                len(snippet),
            )
            return None
        snippet = contents[fnspan.lo : fnspan.lo + fnidx + 1]
        unsafe_idx = snippet.find(b"unsafe ")
        if unsafe_idx == -1:
            return None
        return ExplicitSpan(
            fileid=fnspan.fileid,
            lo=fnspan.lo + unsafe_idx,
            hi=fnspan.lo + unsafe_idx + len(b"unsafe"),
        )

    with tempfile.TemporaryDirectory() as cacgdir:
        # The extractor supplies accurate function byte spans.  Its edges and
        # SCCs are deliberately unused by this whole-program algorithm.
        run_improve_multitool(root, "ExtractCACG", ["--cacg-json-outdir", cacgdir], dir)
        candidates: dict[tuple[Path, int, int], tuple[ExplicitSpan, ExplicitSpan]] = {}
        for item in Path(cacgdir).iterdir():
            if item.is_file() and item.name.endswith(".json"):
                with item.open("rb") as f:
                    cacg_json = json.load(f)
                cacg = CondensedSpanGraph.from_dict(cacg_json)
                for fnspan in cacg.elts:
                    unsafe_span = find_unsafe_span_for_fn_sig(cacg, fnspan)
                    if unsafe_span is None:
                        continue
                    path = (dir / cacg.files[fnspan.fileid]).resolve()
                    candidates[path, fnspan.lo, fnspan.hi] = (fnspan, unsafe_span)

        # Candidate spans originate in different per-crate graphs, whose file
        # ids are not globally meaningful, so erase them directly by path.
        remaining = set(candidates)
        for (path, _, _), (_, marker) in candidates.items():
            hacky_rewrite_fn_range(path, marker.lo, marker.hi, b" " * len("unsafe"))

        while True:
            cp = hermetic.run_cargo_on_translated_code(
                ["check", "--message-format=json"], cwd=dir, check=False, capture_output=True
            )
            messages = []
            for line in cp.stdout.decode("utf-8").splitlines():
                try:
                    messages.append(json.loads(line))
                except json.JSONDecodeError:
                    continue
            if cp.returncode == 0:
                break

            restore: set[tuple[Path, int, int]] = set()
            for obj in messages:
                if obj.get("reason") != "compiler-message":
                    continue
                message = obj.get("message", {})
                code = (message.get("code") or {}).get("code")
                message_text = str(message.get("message", "")).lower()
                is_trait_impl_mismatch = code in {"E0053", "E0195"} or (
                    "trait" in message_text
                    and ("incompatible" in message_text or "does not match" in message_text)
                )
                if code != "E0133" and not is_trait_impl_mismatch:
                    continue
                for span in message.get("spans", []):
                    if not span.get("is_primary"):
                        continue
                    # Unsafe macro operations can point into the dependency's
                    # definition. Follow nested expansions to the translated
                    # invocation before deciding which function needs unsafe.
                    while span is not None:
                        file_name = span.get("file_name")
                        byte_start = span.get("byte_start")
                        if file_name is not None and byte_start is not None:
                            path = (dir / file_name).resolve()
                            containing = [
                                key
                                for key in remaining
                                if key[0] == path and key[1] <= int(byte_start) <= key[2]
                            ]
                            if containing:
                                restore.add(
                                    min(
                                        containing,
                                        key=lambda key: (key[2] - key[1], key[1], key[2]),
                                    )
                                )
                                break
                        span = (span.get("expansion") or {}).get("span")

            if not restore:
                if not remaining:
                    cp.check_returncode()
                click.echo(
                    "TENJIN WARNING: cargo check failed after removing unsafe markers, "
                    "but no diagnostic identified a candidate function; restoring all markers.",
                    err=True,
                )
                restore = remaining.copy()
            for key in restore:
                marker = candidates[key][1]
                hacky_rewrite_fn_range(key[0], marker.lo, marker.hi, b"unsafe")
            remaining.difference_update(restore)

        # Neither cargo fix nor clippy --fix removes unnecessary unsafe blocks.
        for obj in messages:
            try:
                if (
                    obj["reason"] == "compiler-message"
                    and obj["message"]["code"]["code"] == "unused_unsafe"
                ):
                    span = obj["message"]["spans"][0]
                    hacky_rewrite_fn_range(
                        dir / span["file_name"],
                        span["byte_start"],
                        span["byte_end"],
                        b" " * len("unsafe"),
                    )
            except (KeyError, IndexError, TypeError):
                continue


def hacky_whiteout_first_occurrence_within_first_n_bytes(
    contents: bytes, needle: bytes, n: int
) -> bytes:
    # Find the first occurrence of the needle within the first n bytes
    first_n_bytes = contents[:n]
    start_idx = first_n_bytes.find(needle)
    if start_idx == -1:
        return contents  # No occurrence found, return original contents
    return contents[:start_idx] + (b" " * len(needle)) + contents[start_idx + len(needle) :]


def run_trim_allows(root: Path, dir: Path):
    base_cp = hermetic.run_cargo_on_translated_code(
        ["check", "--message-format=json"], cwd=dir, check=True, capture_output=True
    )

    if base_cp.returncode != 0:
        print("TENJIN NOTE: skipping trim-allows as initial cargo check failed.")
        return

    things_to_trim = [
        b"  dead_code,",
        b"  mutable_transmutes,",
        b"  unused_assignments,",
        b"  unused_mut,",
        b"  unused_mut",
        b"#![feature(extern_types)]",
        b"#![allow(dead_code)]",
        b"#![allow(unused_mut)]",
        b"#![allow(mutable_transmutes)]",
        b"#![allow(unused_assignments)]",
    ]

    def rough_parse_inner_attributes_len(rs_file_content: bytes) -> int:
        """Estimate the length of the inner attribute prefix in a Rust file."""
        lines = rs_file_content.splitlines()
        prelude_len = 0
        for line in lines:
            if line.startswith(b"#![") or line.startswith(b"    ") or line.startswith(b")]"):
                prelude_len += len(line) + 1
            else:
                break
        return prelude_len

    for path in Path(dir).rglob("*.rs"):
        if not path.is_file():
            continue

        rewriter = SpeculativeFileRewriter(path)
        prelude_len = rough_parse_inner_attributes_len(rewriter.original_content)

        for thing in things_to_trim:

            def whiteout_first_thing(contents: bytes) -> bytes:
                return hacky_whiteout_first_occurrence_within_first_n_bytes(
                    contents, thing, prelude_len
                )

            rewriter.update_content_via(whiteout_first_thing)
            changes_made = rewriter.write()
            if changes_made:
                cp = hermetic.run_cargo_on_translated_code(
                    ["check", "--message-format=json"], cwd=dir, check=False, capture_output=True
                )
                if cp.returncode != 0 or len(cp.stdout) > len(base_cp.stdout):
                    # If the check fails, we restore the original content.
                    print(
                        "TENJIN WARNING: cargo check failed after trimming",
                        thing,
                        "in",
                        dir,
                        "restoring original content.",
                    )
                    rewriter.restore()


def run_whiteout_clippy_no_effect_paths(root: Path, dir: Path) -> None:
    """Remove path statements with no effect, as reported by clippy.

    In idiomatic human-written Rust code this rewrite can be behavior-changing
    due to Drop trait implementations but c2rust's output does not yet use any
    non-trivial Drop impls, and it generates no-effect path statements for
    post increment operators."""
    messages, _res = static_measurements_rust.get_clippy_messages_json(dir)

    spans_to_erase: list[ExplicitSpan] = []
    files_map: dict[str, int] = {}
    files_list: list[ResolvedPath] = []

    for obj in messages:
        message = obj.get("message", {})
        if message.get("message") != "path statement with no effect":
            continue

        for span in message.get("spans", []):
            if not span.get("is_primary"):
                continue

            file_name = span.get("file_name")
            if file_name is None:
                continue

            # clippy file_name is relative to the crate root (`dir`)
            abs_path: ResolvedPath = (dir / file_name).resolve()  # TODO test-resolve
            abs_path_str = str(abs_path)

            if abs_path_str not in files_map:
                files_map[abs_path_str] = len(files_list)
                files_list.append(abs_path)

            fileid = files_map[abs_path_str]
            lo = span.get("byte_start")
            hi = span.get("byte_end")

            if lo is not None and hi is not None:
                spans_to_erase.append(ExplicitSpan(fileid=fileid, lo=int(lo), hi=int(hi)))

    if not spans_to_erase:
        return

    def span_to_path(span: ExplicitSpan) -> ResolvedPath:
        return files_list[span.fileid]

    rewriter = SpeculativeSpansEraser(spans_to_erase, span_to_path)
    rewriter.erase_spans()


def run_trivial_numeric_casts_improvement(root: Path, dir: Path) -> None:
    """Remove trivial numeric casts reported by clippy when the result still builds."""

    # Stats
    cargo_build_runs = 0
    cargo_build_failures = 0
    cargo_clippy_runs = 0

    def run_build(cwd: Path) -> bool:
        nonlocal cargo_build_runs, cargo_build_failures
        cargo_build_runs += 1
        # Removing casts can make integer arithmetic default to i32 and overflow.
        # cargo check misses these errors; they are found during code generation.
        cp = hermetic.run_cargo_on_translated_code(
            ["build"],
            cwd=cwd,
            check=False,
            capture_output=True,
        )
        if cp.returncode != 0:
            cargo_build_failures += 1
            return False
        return True

    def get_trivial_casts(cwd: Path) -> list[dict]:
        nonlocal cargo_clippy_runs
        cargo_clippy_runs += 1

        allowed_lints = [
            "unused",
            "static_mut_refs",
            "clippy::missing_safety_doc",
            "clippy::if_same_then_else",
        ]
        clippy_args = ["clippy", "--message-format=json", "--", "-W", "trivial_numeric_casts"]
        for lint in allowed_lints:
            clippy_args.extend(["-A", lint])

        cp = hermetic.run_cargo_on_translated_code(
            clippy_args,
            cwd=cwd,
            check=False,
            capture_output=True,
        )

        messages = []
        if cp.stdout:
            for line in cp.stdout.decode("utf-8").splitlines():
                try:
                    messages.append(json.loads(line))
                except json.JSONDecodeError:
                    continue

        trivial_casts = []
        file_contents: dict[str, str] = {}

        for msg in messages:
            if msg.get("reason") != "compiler-message":
                continue

            message = msg.get("message", {})
            if msg_code := message.get("code", {}):
                if not msg_code or msg_code.get("code") != "trivial_numeric_casts":
                    continue

            for span in message.get("spans", []):
                if not span.get("is_primary"):
                    continue

                file_path = dir / span["file_name"]
                if str(file_path) not in file_contents:
                    try:
                        with open(file_path, "r", encoding="utf-8") as f:
                            file_contents[str(file_path)] = f.read()
                    except FileNotFoundError:
                        continue

                content = file_contents[str(file_path)]
                span_text = content[span["byte_start"] : span["byte_end"]]

                if span["byte_start"] > 60:
                    # Quick hack: type-inferred variable initializers are not safe to remove
                    # annotations from, because the type of a constant may change when
                    # the cast is removed, changing the meaning of the code.
                    preceding_text = content[span["byte_start"] - 60 : span["byte_start"]]
                    if ";" in preceding_text:
                        preceding_text = preceding_text.split(";")[-1]
                    # (`const` items, not `*const` pointer types.)
                    if " let " in preceding_text or re.search(r"(?<!\*)\bconst ", preceding_text):
                        let_idx = preceding_text.rfind(" let ")
                        col_idx = preceding_text.rfind(": ")
                        eql_idx = preceding_text.rfind("=")
                        if let_idx != -1 and let_idx < col_idx < eql_idx:
                            # This is a let binding with an explicit type annotation; safe to remove.
                            pass
                        else:
                            continue

                if " as " in span_text:
                    val_part = span_text.split(" as ")[0].strip()
                    cleaned_val = val_part.replace("_", "")
                    try:
                        int(cleaned_val, base=0)
                        trivial_casts.append(span)
                    except ValueError:
                        continue
        return trivial_casts

    def apply_removals(casts: list[dict]) -> dict[str, SpeculativeFileRewriter]:
        rewriters: dict[str, SpeculativeFileRewriter] = {}
        for span in casts:
            file_name = span["file_name"]
            if file_name not in rewriters:
                rewriters[file_name] = SpeculativeFileRewriter(dir / file_name)

            rewriter = rewriters[file_name]

            def create_replacer(span_to_replace: dict):
                def replacer(content: bytes) -> bytes:
                    start = span_to_replace["byte_start"]
                    end = span_to_replace["byte_end"]
                    original_snippet = content[start:end]

                    as_index = original_snippet.find(b" as ")
                    if as_index != -1:
                        value_part = original_snippet[:as_index]
                        padding = b" " * (len(original_snippet) - len(value_part))
                        new_snippet = value_part + padding
                        return content[:start] + new_snippet + content[end:]
                    return content

                return replacer

            rewriter.update_content_via(create_replacer(span))

        for rewriter in rewriters.values():
            rewriter.write()
        return rewriters

    def revert_removals(rewriters: dict[str, SpeculativeFileRewriter]):
        for rewriter in rewriters.values():
            rewriter.restore()

    def span_to_tuple(span) -> tuple[str, int, int]:
        return (span["file_name"], span["byte_start"], span["byte_end"])

    def find_all_bad_and_apply_good(casts: list[dict]) -> list[dict]:
        if not casts:
            return []

        rewriters = apply_removals(casts)
        if run_build(dir):
            # All good, leave applied.
            return []

        revert_removals(rewriters)

        if len(casts) == 1:
            return casts

        mid = len(casts) // 2
        h1 = casts[:mid]
        h2 = casts[mid:]

        bad1 = find_all_bad_and_apply_good(h1)
        # Good ones from h1 are now applied.

        bad2 = find_all_bad_and_apply_good(h2)
        # Good ones from h2 are now applied.

        return bad1 + bad2

    removed_count = 0
    known_failing_spans: set[tuple[str, int, int]] = set()
    while True:
        current_casts = get_trivial_casts(dir)
        current_spans = {span_to_tuple(c) for c in current_casts}

        if not current_spans or current_spans.issubset(known_failing_spans):
            break

        casts_to_try = [c for c in current_casts if span_to_tuple(c) not in known_failing_spans]

        new_failures = find_all_bad_and_apply_good(casts_to_try)

        removed_count += len(casts_to_try) - len(new_failures)

        for failure in new_failures:
            known_failing_spans.add(span_to_tuple(failure))

        # Even if we had no new failures, we must loop and check again
        # in case clippy didn't feed us all the trivial casts in one go.

    print(
        f"TENJIN: Trivial numeric cast removal: Ran cargo clippy+build {cargo_clippy_runs}+{cargo_build_runs} times,"
        f" with {cargo_build_failures} failures."
    )
    print(f"TENJIN: Trivial numeric cast removal: Removed {removed_count} casts.")


def elapsed_ms_of_ns(start_ns: int, end_ns: int) -> float:
    """Calculate elapsed time in milliseconds from nanoseconds."""
    return (end_ns - start_ns) / 1_000_000.0


def copy_translation_output(source: Path, destination: Path) -> None:
    """Copy a source snapshot, moving its Cargo build cache to the new stage."""
    shutil.copytree(
        source,
        destination,
        ignore=lambda directory, _names: ["target"] if Path(directory) == source else [],
    )
    target = source / "target"
    if target.exists():
        target.rename(destination / "target")


def run_improvement_passes(
    root: Path, output: Path, resultsdir: Path, tracker: ingest_tracking.TimingRepo
) -> Path:
    def run_cargo_fmt(_root: Path, dir: Path) -> CompletedProcess:
        cp1 = hermetic.run_cargo_in(
            ["fmt"],
            cwd=dir,
            check=False,  # formatting failure is not a fatal error
            capture_output=True,
        )
        if cp1.returncode != 0:
            if b"left behind trailing whitespace" in cp1.stderr:
                for rs_file in dir.rglob("*.rs"):
                    if not rs_file.is_file():
                        continue
                    with rs_file.open("r", encoding="utf-8") as f:
                        lines = f.readlines()
                    with rs_file.open("w", encoding="utf-8") as f:
                        for line in lines:
                            f.write(line.rstrip() + "\n")
                cp2 = hermetic.run_cargo_on_translated_code(
                    ["fmt"],
                    cwd=dir,
                    check=False,
                    capture_output=True,
                )
                return cp2
        return cp1

    def run_cargo_fix(_root: Path, dir: Path) -> CompletedProcess:
        return hermetic.run_cargo_on_translated_code(
            ["fix", "--allow-no-vcs", "--allow-dirty"],
            cwd=dir,
            check=True,
            capture_output=True,
        )

    def run_cargo_clippy_fix(_root: Path, dir: Path) -> CompletedProcess:
        return hermetic.run_cargo_on_translated_code(
            ["clippy", "--fix", "--allow-no-vcs", "--allow-dirty"],
            cwd=dir,
            check=True,
            capture_output=True,
        )

    improvement_passes: list[tuple[str, Callable[[Path, Path], CompletedProcess | None]]] = [
        (
            "synsub",
            lambda root, dir: run_improve_synsub(root, ["--modify-in-place"], dir),
        ),
        (
            "lift-call-args",
            lambda root, dir: run_improve_lift_call_args(root, ["--modify-in-place"], dir),
        ),
        ("fmt", run_cargo_fmt),
        ("fix", run_cargo_fix),
        (
            "trimdead",
            lambda root, dir: run_improve_multitool(
                root, "TrimDeadItems", ["--modify-in-place"], dir
            ),
        ),
        ("ununsafe", run_un_unsafe_improvement),
        # We run `fix` immedately after removing unsafe markers, because
        # removing an unsafe marker on a block may have rendered
        # the block safe, and therefore subject to removal.
        # But if we format first, the block may not be removable by `fix`!
        ("fix", run_cargo_fix),
        # Numeric cast removal should come before `clippy fix` because the latter
        # can collapse literal casts into suffixed literals, which won't be counted
        # as fixable.
        ("trivial-numeric-casts", run_trivial_numeric_casts_improvement),
        ("clippy-fix", run_cargo_clippy_fix),
        ("clippy-whiteout-no-effect-paths", run_whiteout_clippy_no_effect_paths),
        ("trim-allows", run_trim_allows),
        ("fmt", run_cargo_fmt),
    ]

    prev = output
    for counter, (tag, func) in enumerate(improvement_passes, start=1):
        newdir = resultsdir / f"{counter:02d}_{tag}"
        with tracker.tracking(f"improvement_pass_{counter:02d}_{tag}", newdir) as _step:
            start_ns = time.perf_counter_ns()
            copy_translation_output(prev, newdir)
            # Run the actual improvement pass, modifying the contents of `newdir`.
            cp_or_None: CompletedProcess | None = func(root, newdir)
            if cp_or_None is not None:
                _step.update_sub(cp_or_None)
                if cp_or_None.returncode != 0:
                    print(
                        f"TENJIN WARNING: improvement pass {counter} ({tag}) failed, skipping further passes."
                    )
                    break

            mid_ns = time.perf_counter_ns()
            # Assumption: the first two passes are `synsub` and `lift-call-args`.
            # The output of synsub is assumed to be type-correct but not necessarily
            # borrowck-correct, so we only run `cargo check` on passes after the first.
            if counter > 1:
                # Use explicit toolchain for checks because c2rust may use extern_types which is unstable.
                quiet_cargo(["check"], cwd=newdir)
                # Remove workspace artifacts, retaining dependencies for the next pass.
                quiet_cargo(
                    [
                        "clean",
                        *cargo_workspace_helpers.flags_for_all_cargo_workspace_packages(newdir),
                    ],
                    cwd=newdir,
                )
                # Ensure any plugin results are also removed, since they may prevent
                # subsequent passes from running correctly.
                for child in (newdir / "target").glob("plugin-*"):
                    if child.is_dir():
                        shutil.rmtree(child)
            end_ns = time.perf_counter_ns()

            core_ms = round(elapsed_ms_of_ns(start_ns, mid_ns))
            cleanup_ms = round(elapsed_ms_of_ns(mid_ns, end_ns))

            print(
                "Improvement pass",
                counter,
                tag,
                "took",
                core_ms,
                "ms (then cleanup took another",
                cleanup_ms,
                "ms)",
            )
            print()
            print()
            print()
            prev = newdir

    return prev
