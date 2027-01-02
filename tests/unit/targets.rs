//! Programs compiled for each version of Python a program can be compiled for
//! (`CompilerOptions::target_version`), from one build of the compiler.
//!
//! Expected values are what that version of CPython answers for the same
//! source: 3.13 and 3.14.

#[path = "../utils/harness.rs"]
mod harness;

#[allow(unused_imports)]
use harness::*;
use waspy::PythonVersion::{self, Py313, Py314, Py315};

/// Run a program's `__main__` block for each version, and compare what it
/// prints.
fn prints(source: &str, wants: &[(PythonVersion, &str)]) {
    for (target, want) in wants {
        let run = run_main_for(source, *target);
        assert_eq!(run.stderr, "", "stderr for {target}");
        assert_eq!(run.stdout, *want, "stdout for {target}");
    }
}

/// A source is refused for `target`, and the refusal has `needle`.
fn refused(source: &str, target: PythonVersion, needle: &str) {
    let err = try_compile_for(&dedent(source), target).expect_err("this must be refused");
    assert!(err.contains(needle), "expected `{needle}` in: {err}");
}

#[test]
fn the_default_is_3_13() {
    assert_eq!(PythonVersion::default(), Py313);
    assert_eq!(waspy::CompilerOptions::default().target_version, Py313);
    assert!(!Py313.is_preview());
}

#[test]
fn versions_parse_and_print() {
    for version in PythonVersion::ALL {
        assert_eq!(version.to_string().parse(), Ok(*version));
    }
    let err = "3.9".parse::<PythonVersion>().unwrap_err().to_string();
    assert_eq!(
        err,
        "cannot compile for Python '3.9': the versions are 3.13, 3.14, 3.15"
    );
}

/// Each check takes the branch of the version compiled for: around function
/// definitions, in a class body, in a function, in an expression, and through
/// `from sys import version_info as ...`.
#[test]
fn version_checks_take_the_target_branch() {
    prints(
        r#"import sys
from sys import version_info as running

if sys.version_info >= (3, 14):
    def label() -> str:
        return "new"
elif sys.version_info >= (3, 13):
    def label() -> str:
        return "base"
else:
    def label() -> str:
        return "old"

class Box:
    if sys.version_info < (3, 14):
        kind = "before"
    else:
        kind = "after"

def pick() -> int:
    if not (running >= (3, 14)):
        return 13
    return 14

if __name__ == "__main__":
    print(label(), Box.kind, pick())
    print(sys.version_info[:2], sys.version_info.major, sys.version_info[1])
    print(sys.version_info >= (3, 14), sys.version_info[:2] == (3, 13), sys.version_info > (3, 13))
    print("late" if (3, 14) <= sys.version_info else "early")
    n = 2
    if sys.version_info >= (3, 14) and n > 1:
        print("both")
    print(sys.version.split(".")[:2])
"#,
        &[
            (
                Py313,
                r#"base before 13
(3, 13) 3 13
False True True
early
['3', '13']
"#,
            ),
            (
                Py314,
                r#"new after 14
(3, 14) 3 14
True False True
late
both
['3', '14']
"#,
            ),
        ],
    );
}

/// The branch not taken is never compiled, so it may hold what the compiler
/// refuses.
#[test]
fn the_other_branch_is_not_compiled() {
    let source = dedent(
        r#"
        import sys
        import operator

        if sys.version_info >= (3, 14):
            def unset(x: str) -> bool:
                return operator.is_none(x)
        else:
            def unset(x: str) -> bool:
                return x is None

        if __name__ == "__main__":
            print(unset("a"))
        "#,
    );
    prints(
        &source,
        &[(Py313, "False\n"), (Py314, "False\n"), (Py315, "False\n")],
    );
}

/// A name that is not the `sys` module's is not read as it, and a `sys`
/// imported in one function says nothing of another.
#[test]
fn only_the_sys_module_has_the_version() {
    prints(
        &dedent(
            r#"
            class Info:
                def __init__(self) -> None:
                    self.version_info = 7

            def read(sys: Info) -> bool:
                return sys.version_info >= 8

            if __name__ == "__main__":
                print(read(Info()))
            "#,
        ),
        &[(Py313, "False\n"), (Py314, "False\n")],
    );
    refused(
        r#"
        def a() -> str:
            import sys
            return sys.platform

        def b() -> bool:
            return sys.version_info >= (3, 14)
        "#,
        Py314,
        "sys",
    );
}

/// The version as a whole is not a value a program can hold.
#[test]
fn the_version_as_a_value_is_refused() {
    refused(
        r#"
        import sys

        def f() -> str:
            return str(sys.version_info)
        "#,
        Py313,
        "sys.version_info",
    );
}

/// `\B` matches an empty subject from 3.14 on, in a pattern compiled with the
/// program and in one compiled when it runs.
#[test]
fn non_boundary_on_an_empty_subject() {
    prints(
        r#"import re
if __name__ == "__main__":
    print(re.search(r"\B", ""), re.findall(r"\B", ""), re.sub(r"\B", "-", ""), re.sub(r"\B", "-", "ab c"))
    print(re.search(rb"\B", b""), re.search(r"(?a)\B", ""), re.search(r"\b", ""))
    p = "\\" + "B"
    print(re.search(p, ""), re.match(p + "x", ""))
"#,
        &[
            (
                Py313,
                r#"None []  a-b c
None None None
None None
"#,
            ),
            (
                Py314,
                r#"<re.Match object; span=(0, 0), match=''> [''] - a-b c
<re.Match object; span=(0, 0), match=b''> <re.Match object; span=(0, 0), match=''> None
<re.Match object; span=(0, 0), match=''> None
"#,
            ),
        ],
    );
}

/// What a later version adds is refused for an earlier one, naming the
/// version that has it, however it is reached.
#[test]
fn an_addition_names_the_version_that_has_it() {
    let hint = "operator.is_none needs Python 3.14, and this is compiled for 3.13. Hint: compile \
                with --python 3.14";
    let read = "import operator\n\ndef f(x: str) -> bool:\n    return operator.is_none(x)\n";
    let import = "from operator import is_none\n\ndef f(x: str) -> bool:\n    return is_none(x)\n";
    for source in [read, import] {
        refused(source, Py313, hint);
        for target in [Py314, Py315] {
            try_compile_for(source, target).expect("compiles");
        }
    }
    // A name no version has is refused without the hint.
    let err = try_compile_for("from operator import nope\n", Py313).unwrap_err();
    assert!(!err.contains("--python"), "{err}");
}

/// Heapq's max-heap functions, which 3.14 added, on ints, tuples, and strings.
/// 3.13 has none of them.
#[test]
fn heapq_max_heap() {
    let source = r#"
import heapq

def main() -> None:
    h = [9, 4, 1, 1, 3]
    print(heapq.heapreplace_max(h, 2), h)
    print(heapq.heappushpop_max(h, 0), heapq.heappushpop_max(h, 7), h)
    tasks: list[tuple[int, str]] = []
    for task in [(1, "plan"), (3, "ship"), (2, "write"), (3, "test")]:
        heapq.heappush_max(tasks, task)
    print([heapq.heappop_max(tasks) for _ in range(4)], tasks)
    words = ["fig", "kiwi", "apple", "pear", "date"]
    heapq.heapify_max(words)
    print(words, heapq.heappushpop_max(words, "zest"))
    empty: list[int] = []
    print(heapq.heappushpop_max(empty, 1), empty)

if __name__ == "__main__":
    main()
"#;
    let want = "9 [4, 3, 1, 1, 2]\n4 7 [3, 2, 1, 1, 0]\n[(3, 'test'), (3, 'ship'), (2, 'write'), (1, 'plan')] []\n['pear', 'kiwi', 'apple', 'fig', 'date'] zest\n1 []\n";
    prints(source, &[(Py314, want), (Py315, want)]);
    for name in [
        "heapify_max",
        "heappush_max",
        "heappop_max",
        "heapreplace_max",
        "heappushpop_max",
    ] {
        refused(
            &format!("from heapq import {name}\n"),
            Py313,
            &format!("heapq.{name} needs Python 3.14"),
        );
    }
}

/// Every file of a program is compiled for the one version.
#[test]
fn every_file_has_the_same_target() {
    let sources = [
        (
            "main.py",
            "from compat import label\n\nif __name__ == \"__main__\":\n    print(label())\n",
        ),
        (
            "compat.py",
            "import sys\n\nif sys.version_info >= (3, 14):\n    def label() -> str:\n        \
             return \"new\"\nelse:\n    def label() -> str:\n        return \"old\"\n",
        ),
    ];
    for (target, want) in [(Py313, "old\n"), (Py314, "new\n")] {
        let options = waspy::CompilerOptions {
            optimize: false,
            verbosity: waspy::Verbosity::Quiet,
            target_version: target,
            ..waspy::CompilerOptions::default()
        };
        let wasm = waspy::compile_multiple_python_files_with_options(&sources, &options)
            .expect("compiles");
        assert_eq!(run_wasm_main(&wasm, Host::default()).0.stdout, want);
    }
}

/// A target lasts for its own compilation, a failed one included.
#[test]
fn a_target_does_not_outlive_its_compilation() {
    let source = "import sys\n\ndef f() -> int:\n    return sys.version_info.minor\n";
    try_compile_for(source, Py315).expect("compiles");
    assert_eq!(call_i32(source, "f"), 13);
    try_compile_for("def f(:\n", Py314).expect_err("a syntax error");
    assert_eq!(call_i32(source, "f"), 13);
}

/// The patterns of `re_patterns_computed_at_run_time` (`unit/stdlib.rs`),
/// whose output under CPython 3.14 is recorded beside 3.13's.
#[test]
fn patterns_answer_as_3_14() {
    let source = include_str!("../fixtures/re/runtime_patterns.py");
    let want = include_str!("../fixtures/re/runtime_patterns.3.14.out");
    let want_3_13 = include_str!("../fixtures/re/runtime_patterns.out");
    // With a collection at every statement, the patterns the two versions
    // answer differently are enough.
    let stressed = std::env::var_os("WASPY_GC_STRESS").is_some();
    let kept = |line: usize| {
        !stressed || want.lines().nth(line).unwrap() != want_3_13.lines().nth(line).unwrap()
    };
    let mut calls = 0..;
    let program: String = source
        .lines()
        .filter(|line| !line.starts_with("    show(") || kept(calls.next().unwrap()))
        .map(|line| format!("{line}\n"))
        .collect();
    let want: Vec<&str> = want
        .lines()
        .enumerate()
        .filter(|(line, _)| kept(*line))
        .map(|(_, text)| text)
        .collect();
    let run = run_main_for(&program, Py314);
    assert_eq!(run.stderr, "", "stderr");
    for (got, want) in run.stdout.lines().zip(&want) {
        assert_eq!(got, *want);
    }
    assert_eq!(run.stdout.lines().count(), want.len());
}

/// The versions the weekly check holds to their CPython
/// (`scripts/cpython_check.py`) are the ones that are not previews.
#[test]
fn the_weekly_check_holds_every_finished_version() {
    let listed: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/cpython_differences.json")).unwrap();
    let finished: Vec<String> = PythonVersion::ALL
        .iter()
        .filter(|v| !v.is_preview())
        .map(|v| v.to_string())
        .collect();
    assert_eq!(listed["stable"], serde_json::json!(finished));
}
