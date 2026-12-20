//! Regression tests for the silent miscompiles the whole-program work turned
//! up: constructs that compiled "successfully" and then answered something
//! CPython does not.
//!
//! Every expected value here is what CPython answers for the same source, so a
//! failure is a divergence from the reference implementation rather than a
//! change in what the compiler happens to do. The defects fall into three
//! groups:
//!
//! 1. **Method dispatch.** A method the compiler did not implement was dropped
//!    on the floor (lists) or emitted an invalid module blamed on code
//!    generation (strings), and extra arguments to a method it did implement
//!    were ignored. `list.pop(i)` read its index and never used it, and
//!    `list.index(v)` branched past the position it found.
//! 2. **Constant folding.** A method folded on a literal receiver took a
//!    different path from the same method on a variable, so a feature test
//!    with a literal passed while real code answered wrong: `split(sep)` folded
//!    into a string spelling a list, and fixed-point formatting broke ties on
//!    the wrong digit.
//! 3. **Error surfacing.** A parse or lowering failure on the file and
//!    multi-file paths, which is how every user compiles, was logged as a
//!    warning and the file skipped. One bad function took its whole module
//!    down, and a build with a module missing reported success.
//!
//! `memory_safety.rs` holds the earlier round of the same exercise (growth,
//! aliasing, checked indexing, f-string interpolation); this file starts where
//! that one left off.

#[path = "../utils/harness.rs"]
mod harness;

use harness::{
    call_f64, call_i32, call_i32_1, call_i32_traps, call_str, call_str_1, dedent,
    instantiate_wasm_with, run_main, try_compile, try_compile_multi, Host,
};

// ---------------------------------------------------------------------------
// A method the compiler does not implement
// ---------------------------------------------------------------------------

/// An unknown method on each receiver kind names the method, the receiver, and
/// the enclosing function. The *list* receiver used to discard the receiver and
/// push a 0, so `xs.frobnicate()` compiled and did nothing, which is how
/// `sort` and `reverse` came to silently no-op for a whole release. The
/// *string* receiver dropped its `(offset, length)` and pushed nothing, so the
/// module failed WebAssembly validation and the error blamed code generation
/// rather than naming the method.
#[test]
fn unknown_methods_name_the_method_and_the_receiver() {
    let list = "from typing import List\n\
                \n\
                def f() -> int:\n\
                \x20   xs: List[int] = [1]\n\
                \x20   xs.frobnicate()\n\
                \x20   return xs[0]\n";
    let err = try_compile(list).expect_err("an unknown list method must be rejected");
    assert!(
        err.contains("frobnicate") && err.contains("list") && err.contains("in function 'f'"),
        "expected the method, receiver, and function, got: {err}"
    );

    let string = "def f() -> int:\n\
                  \x20   w = \"abc\"\n\
                  \x20   return len(w.frobnicate())\n";
    let err = try_compile(string).expect_err("an unknown string method must be rejected");
    assert!(
        err.contains("frobnicate") && err.contains("str"),
        "expected the method and receiver, got: {err}"
    );
    assert!(
        !err.contains("code generation bug"),
        "an unsupported method is not a codegen bug: {err}"
    );

    let dict = "from typing import Dict\n\
                \n\
                def f() -> int:\n\
                \x20   d: Dict[str, int] = {\"a\": 1}\n\
                \x20   d.frobnicate()\n\
                \x20   return d[\"a\"]\n";
    let err = try_compile(dict).expect_err("an unknown dict method must be rejected");
    assert!(
        err.contains("frobnicate") && err.contains("dict"),
        "expected the method and receiver, got: {err}"
    );
}

/// The hint on an unknown list method lists what *is* supported, and it stays
/// in step with the implementation: `sort` and `reverse` shipped without being
/// added to it, so the error told a reader to use methods it had just refused
/// to admit existed.
#[test]
fn the_unknown_list_method_hint_names_every_supported_method() {
    let src = "from typing import List\n\
               \n\
               def f() -> int:\n\
               \x20   xs: List[int] = [1]\n\
               \x20   xs.frobnicate()\n\
               \x20   return xs[0]\n";
    let err = try_compile(src).expect_err("an unknown list method must be rejected");
    for method in [
        "append", "clear", "count", "extend", "index", "insert", "pop", "remove", "reverse", "sort",
    ] {
        assert!(err.contains(method), "hint omits `{method}`: {err}");
    }
}

/// Every list-method arm read the arguments it needed and ignored the rest, so
/// `xs.append(3, 4)` compiled successfully and appended only the 3, and
/// `xs.clear(9)` dropped its argument. CPython raises `TypeError` for both.
#[test]
fn extra_arguments_to_a_list_method_are_rejected() {
    let too_many = "from typing import List\n\
                    \n\
                    def f() -> int:\n\
                    \x20   xs: List[int] = [2, 1]\n\
                    \x20   xs.append(3, 4)\n\
                    \x20   return len(xs)\n";
    let err = try_compile(too_many).expect_err("two arguments to append must be rejected");
    assert!(
        err.contains("append") && err.contains("got 2"),
        "expected an arity error naming append, got: {err}"
    );

    let on_clear = "from typing import List\n\
                    \n\
                    def f() -> int:\n\
                    \x20   xs: List[int] = [2, 1]\n\
                    \x20   xs.clear(9)\n\
                    \x20   return len(xs)\n";
    let err = try_compile(on_clear).expect_err("an argument to clear must be rejected");
    assert!(
        err.contains("clear") && err.contains("got 1"),
        "expected an arity error naming clear, got: {err}"
    );

    let too_few = "from typing import List\n\
                   \n\
                   def f() -> int:\n\
                   \x20   xs: List[int] = [2, 1]\n\
                   \x20   xs.insert(0)\n\
                   \x20   return len(xs)\n";
    let err = try_compile(too_few).expect_err("one argument to insert must be rejected");
    assert!(
        err.contains("insert") && err.contains("got 1"),
        "expected an arity error naming insert, got: {err}"
    );
}

/// The arity check must not reject the calls Python accepts, including the
/// optional argument on `pop` and the `reverse` keyword on `sort` that lowering
/// rewrites into a positional one.
#[test]
fn every_supported_list_method_arity_still_compiles() {
    let src = "from typing import List\n\
               \n\
               def f() -> int:\n\
               \x20   xs: List[int] = [3, 1]\n\
               \x20   xs.append(2)\n\
               \x20   xs.insert(0, 9)\n\
               \x20   xs.sort()\n\
               \x20   xs.sort(reverse=True)\n\
               \x20   ys: List[int] = [5, 4]\n\
               \x20   ys.clear()\n\
               \x20   xs.pop()\n\
               \x20   xs.pop(0)\n\
               \x20   xs.reverse()\n\
               \x20   xs.extend(ys)\n\
               \x20   return len(xs) * 100 + xs.count(2) * 10 + xs.index(2)\n";
    // CPython: [3, 1] -> append/insert/sort/sort(reverse) -> [9, 3, 2, 1],
    // pop() -> [9, 3, 2], pop(0) -> [3, 2], reverse -> [2, 3], extend([]) ->
    // [2, 3]. len 2, count(2) 1, index(2) 0.
    assert_eq!(call_i32(src, "f"), 210);
}

// ---------------------------------------------------------------------------
// list.pop(i) ignored its index
// ---------------------------------------------------------------------------

/// `pop(i)` evaluated its index, stored it, used it for the load, and then
/// decremented the length without moving anything: the element it answered was
/// right and the list it left behind was wrong. `[9, 3, 2].pop(0)` answered 9
/// and left `[9, 3]` where CPython leaves `[3, 2]`. This is the same defect
/// `insert` had, in the other direction.
#[test]
fn pop_removes_the_element_at_its_index() {
    let src = "from typing import List\n\
               \n\
               def rest(i: int) -> int:\n\
               \x20   xs: List[int] = [9, 3, 2]\n\
               \x20   xs.pop(i)\n\
               \x20   return xs[0] * 10 + xs[1]\n\
               \n\
               def popped(i: int) -> int:\n\
               \x20   xs: List[int] = [9, 3, 2]\n\
               \x20   return xs.pop(i)\n";
    assert_eq!(call_i32_1(src, "rest", 0), 32); // [3, 2]
    assert_eq!(call_i32_1(src, "rest", 1), 92); // [9, 2]
    assert_eq!(call_i32_1(src, "rest", 2), 93); // [9, 3]
    assert_eq!(call_i32_1(src, "popped", 0), 9);
    assert_eq!(call_i32_1(src, "popped", 1), 3);
    assert_eq!(call_i32_1(src, "popped", 2), 2);
}

/// A bare `pop()` still takes the last element, and a negative index counts
/// from the end the way it does everywhere else in the subset.
#[test]
fn pop_defaults_to_the_last_element_and_accepts_a_negative_index() {
    let src = "from typing import List\n\
               \n\
               def last() -> int:\n\
               \x20   xs: List[int] = [9, 3, 2]\n\
               \x20   xs.pop()\n\
               \x20   return xs[0] * 10 + xs[1]\n\
               \n\
               def negative() -> int:\n\
               \x20   xs: List[int] = [9, 3, 2]\n\
               \x20   xs.pop(-2)\n\
               \x20   return xs[0] * 10 + xs[1]\n";
    assert_eq!(call_i32(src, "last"), 93); // [9, 3]
    assert_eq!(call_i32(src, "negative"), 92); // [9, 2]
}

/// The shift moves whole slots, so an element wider than a word relocates
/// intact: a float keeps its f64 bits and a string keeps its blob offset.
#[test]
fn pop_relocates_wide_elements() {
    let floats = "from typing import List\n\
                  \n\
                  def popped() -> float:\n\
                  \x20   xs: List[float] = [1.5, 2.5, 3.5]\n\
                  \x20   return xs.pop(0)\n\
                  \n\
                  def rest() -> float:\n\
                  \x20   xs: List[float] = [1.5, 2.5, 3.5]\n\
                  \x20   xs.pop(0)\n\
                  \x20   return xs[0] + xs[1]\n";
    assert_eq!(call_f64(floats, "popped"), 1.5);
    assert_eq!(call_f64(floats, "rest"), 6.0);

    let strings = "from typing import List\n\
                   \n\
                   def popped() -> str:\n\
                   \x20   xs: List[str] = [\"aa\", \"bb\", \"cc\"]\n\
                   \x20   return xs.pop(1)\n\
                   \n\
                   def rest() -> str:\n\
                   \x20   xs: List[str] = [\"aa\", \"bb\", \"cc\"]\n\
                   \x20   xs.pop(1)\n\
                   \x20   return xs[0] + xs[1]\n";
    assert_eq!(call_str(strings, "popped"), "bb");
    assert_eq!(call_str(strings, "rest"), "aacc");
}

// ---------------------------------------------------------------------------
// list.index(v) branched past the position it found
// ---------------------------------------------------------------------------

/// The search loop pushed the matching position and then `br`-ed out of the
/// enclosing block. A branch to a label whose result type is empty discards
/// whatever sits above it, so the position was thrown away and execution fell
/// through to the `-1` after the loop: `[2, 3].index(2)` answered -1 for a
/// value the list held, and reported success.
#[test]
fn index_answers_the_position_it_found() {
    let src = "from typing import List\n\
               \n\
               def first() -> int:\n\
               \x20   xs: List[int] = [2, 3]\n\
               \x20   return xs.index(2)\n\
               \n\
               def last() -> int:\n\
               \x20   xs: List[int] = [5, 7, 9]\n\
               \x20   return xs.index(9)\n\
               \n\
               def repeated() -> int:\n\
               \x20   xs: List[int] = [4, 8, 4]\n\
               \x20   return xs.index(4)\n";
    assert_eq!(call_i32(src, "first"), 0);
    assert_eq!(call_i32(src, "last"), 2);
    assert_eq!(call_i32(src, "repeated"), 0); // the *first* occurrence

    let strings = "from typing import List\n\
                   \n\
                   def f() -> int:\n\
                   \x20   xs: List[str] = [\"aa\", \"bb\"]\n\
                   \x20   return xs.index(\"bb\")\n";
    assert_eq!(call_i32(strings, "f"), 1);

    let floats = "from typing import List\n\
                  \n\
                  def f() -> int:\n\
                  \x20   xs: List[float] = [1.5, 2.5]\n\
                  \x20   return xs.index(2.5)\n";
    assert_eq!(call_i32(floats, "f"), 1);
}

/// `count` shares the scan and was always right, which is why nothing caught
/// `index`: the two look interchangeable from the outside.
#[test]
fn count_still_counts() {
    let src = "from typing import List\n\
               \n\
               def present() -> int:\n\
               \x20   xs: List[int] = [2, 3, 2]\n\
               \x20   return xs.count(2)\n\
               \n\
               def absent() -> int:\n\
               \x20   xs: List[int] = [2, 3]\n\
               \x20   return xs.count(8)\n";
    assert_eq!(call_i32(src, "present"), 2);
    assert_eq!(call_i32(src, "absent"), 0);
}

// ---------------------------------------------------------------------------
// A method folded on a literal took a different path from one on a variable
// ---------------------------------------------------------------------------

/// `split(sep)` on a *literal* receiver folded, for a constant separator, into
/// a string spelling the result the way Python's `repr` does: `"a b a"
/// .split(" ")` became the 15-byte `['a', 'b', 'a']`. `len()` answered 15
/// instead of 3, iterating it walked characters, and using one as a dict key
/// trapped. There is no list constant to fold into, so the runtime path is the
/// only correct one, and `s.split(sep)` on a variable always took it.
#[test]
fn split_on_a_literal_answers_what_split_on_a_variable_does() {
    let src = "def literal_with_sep() -> int:\n\
               \x20   return len(\"a b a\".split(\" \"))\n\
               \n\
               def literal_without_sep() -> int:\n\
               \x20   return len(\"a b a\".split())\n\
               \n\
               def variable_with_sep() -> int:\n\
               \x20   s = \"a b a\"\n\
               \x20   return len(s.split(\" \"))\n\
               \n\
               def first_part() -> str:\n\
               \x20   return \"a b a\".split(\" \")[0]\n";
    assert_eq!(call_i32(src, "literal_with_sep"), 3);
    assert_eq!(call_i32(src, "literal_without_sep"), 3);
    assert_eq!(call_i32(src, "variable_with_sep"), 3);
    assert_eq!(call_str(src, "first_part"), "a");
}

/// The shape that found it: counting the pieces of a literal into a dict. The
/// folded string made every character its own key, and the lookup trapped.
#[test]
fn a_literal_split_accumulates_into_a_dict() {
    let src = "from typing import Dict\n\
               \n\
               def f() -> int:\n\
               \x20   d: Dict[str, int] = {}\n\
               \x20   for w in \"a b a\".split(\" \"):\n\
               \x20       d[w] = d.get(w, 0) + 1\n\
               \x20   return len(d) * 100 + d[\"a\"]\n";
    assert_eq!(call_i32(src, "f"), 202); // two distinct keys, "a" seen twice
}

/// Fixed-point formatting rounds to nearest with ties to even, the way
/// IEEE-754 and CPython both do. At `.0f` there is no fraction digit whose
/// parity could break a tie, so the digit that decides it is the integer
/// part's last one: splitting the value and rounding the fraction alone lost
/// that, and `F64Nearest(0.5)` is 0 whatever sits to its left, so `3.5`
/// printed as `3` where CPython answers `4`. `2.5` and `4.5` were right only
/// because their integer part was already even.
#[test]
fn fixed_point_breaks_ties_toward_even() {
    for (value, expected) in [
        (0.5, "0"),
        (1.5, "2"),
        (2.5, "2"),
        (3.5, "4"),
        (4.5, "4"),
        (5.5, "6"),
        (-2.5, "-2"),
        (-3.5, "-4"),
        (3.2, "3"),
        (3.7, "4"),
    ] {
        let got = format_float(value, 0);
        assert_eq!(got, expected, "f\"{{{value}:.0f}}\" answered {got}");
    }
}

/// Render one float through `f"{x:.Nf}"`. The value is baked into the source
/// because the exported function takes no arguments: the harness's argument
/// helpers pass `i32`s.
fn format_float(value: f64, precision: u32) -> String {
    let src = format!(
        "def f() -> str:\n\
         \x20   x = {value}\n\
         \x20   return f\"{{x:.{precision}f}}\"\n"
    );
    call_str(&src, "f")
}

/// A precision above zero keeps the tie-break on the last fraction digit,
/// which is where it belongs, and a fraction that rounds up carries into the
/// integer part. These cases were already right and must stay that way.
#[test]
fn fixed_point_keeps_its_other_answers() {
    for (value, precision, expected) in [
        (1.25, 1, "1.2"),
        (1.35, 1, "1.4"),
        (1.999, 2, "2.00"),
        (3.4347826086956523, 2, "3.43"),
        (2.675, 2, "2.67"),
        (0.125, 2, "0.12"),
        (0.135, 2, "0.14"),
    ] {
        let got = format_float(value, precision);
        assert_eq!(
            got, expected,
            "f\"{{{value}:.{precision}f}}\" answered {got}"
        );
    }
}

// ---------------------------------------------------------------------------
// A parse or lowering failure was a warning, and the file was skipped
// ---------------------------------------------------------------------------

/// The worst of the lot, because it crosses a module boundary and answers a
/// number. One unsupported construct anywhere in an imported module made the
/// whole module fail to lower, and the failure was logged as a warning and the
/// file skipped: the build succeeded with `helper.py` missing, and `total()`,
/// which calls into it, answered 0 instead of 14. A typo in any imported
/// module reaches this.
#[test]
fn one_bad_function_does_not_drop_its_whole_module() {
    let helper = "from typing import List\n\
                  \n\
                  def rate() -> int:\n\
                  \x20   return 7\n\
                  \n\
                  def broken() -> int:\n\
                  \x20   xs: List[int] = [1]\n\
                  \x20   return sorted(xs, bogus=1)[0]\n";
    let main = "def total() -> int:\n\
                \x20   return rate() * 2\n";
    let err = try_compile_multi(&[("helper.py", helper), ("main.py", main)])
        .expect_err("a module that cannot be lowered must fail the build");
    assert!(
        err.contains("helper.py"),
        "the error must name the file that failed, got: {err}"
    );
    assert!(
        err.contains("bogus"),
        "the error must carry the real cause, got: {err}"
    );
}

/// The same on the single-file path, where the symptom was a misleading
/// message rather than a wrong answer: the located error with its hint was
/// logged as a warning and the caller got "No valid functions found in any of
/// the provided files".
#[test]
fn a_file_that_cannot_be_lowered_reports_why() {
    let src = "X = 1\n\
               if X:\n\
               \x20   def g() -> int:\n\
               \x20       return 1\n\
               \n\
               def f() -> int:\n\
               \x20   return X\n";
    let err = try_compile_multi(&[("only.py", src)])
        .expect_err("a def inside a module-level if must fail the build");
    assert!(
        err.contains("only.py") && err.contains("module-level"),
        "expected the file and the real cause, got: {err}"
    );
    assert!(
        !err.contains("No valid functions found"),
        "the real cause must not be replaced by the empty-module message: {err}"
    );
}

/// A syntax error is reported the same way, with the file named.
#[test]
fn a_file_that_cannot_be_parsed_reports_why() {
    let err = try_compile_multi(&[("broken.py", "def two( ->\n")])
        .expect_err("a syntax error must fail the build");
    assert!(
        err.contains("broken.py") && err.contains("parse"),
        "expected the file and a parse error, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Known-open defects, asserted as they behave today
// ---------------------------------------------------------------------------
//
// These are not fixed. They are pinned here so the behavior cannot drift
// unnoticed and so the fix has a test waiting for it. A known defect with a
// test is a roadmap item; a known defect without one is a future surprise.

/// A lambda's parameters carry no type (#115), so code generation read one as
/// a bare word: `(lambda kv: kv[1])((1, 5))` answered 0 where CPython answers
/// 5, and `(lambda w: len(w))("abcd")` answered 1684234849, the four bytes
/// read as an integer. Both compiled and reported success. The uses that need
/// the type were refused next; now a lambda's parameters are typed from the
/// calls that pass them, so each answers CPython's value.
#[test]
fn a_lambda_parameter_is_typed_from_its_calls() {
    let indexed = "from typing import List, Tuple\n\
                   \n\
                   def f() -> int:\n\
                   \x20   pairs: List[Tuple[int, int]] = [(1, 5)]\n\
                   \x20   g = lambda kv: kv[1]\n\
                   \x20   return g(pairs[0])\n";
    assert_eq!(call_i32(indexed, "f"), 5);

    let measured = "def f() -> int:\n\
                    \x20   g = lambda w: len(w)\n\
                    \x20   return g(\"abcd\")\n";
    assert_eq!(call_i32(measured, "f"), 4);

    let method = "def f() -> str:\n\
                  \x20   g = lambda w: w.upper()\n\
                  \x20   return g(\"ab\")\n";
    assert_eq!(call_str(method, "f"), "AB");
}

/// A parameter nothing types stays untyped, holding only a word, and a use of
/// it that needs a type is refused where code generation meets it. Indexing an
/// untyped value answered 0 even outside a lambda: `def g(kv): return kv[1]`
/// called with 5, where CPython raises TypeError.
#[test]
fn an_untyped_value_that_needs_a_type_is_refused() {
    let lambda = "def apply(fn, v: int) -> int:\n\
                  \x20   return fn(v)\n\
                  \n\
                  def f() -> int:\n\
                  \x20   return apply(lambda kv: kv[0], 5)\n";
    let err = try_compile(lambda).expect_err("indexing an untyped parameter must be rejected");
    assert!(
        err.contains("cannot be indexed") && err.contains("<lambda>"),
        "expected the refusal and the function, got: {err}"
    );

    let def = "def g(kv) -> int:\n\
               \x20   return kv[1]\n\
               \n\
               def f() -> int:\n\
               \x20   return g(5)\n";
    // The parameter takes the int its call passes, which CPython cannot
    // index either.
    let err = try_compile(def).expect_err("indexing an int parameter must be rejected");
    assert!(
        err.contains("'int' object is not subscriptable"),
        "got: {err}"
    );
}

/// The refusal above must stay narrow. Arithmetic and comparison on an untyped
/// parameter are fine, because an untyped word already behaves as the `i32`
/// they assume, so the lambdas that do work keep working: a plain expression,
/// a capture of an enclosing variable, and a `sorted()` key.
#[test]
fn lambdas_that_do_not_need_their_parameter_type_still_work() {
    let src = "from typing import List\n\
               \n\
               def arithmetic() -> int:\n\
               \x20   f = lambda a, b: a * b + 1\n\
               \x20   return f(3, 4)\n\
               \n\
               def capture() -> int:\n\
               \x20   n = 10\n\
               \x20   f = lambda v: v + n\n\
               \x20   return f(5)\n\
               \n\
               def sort_key() -> int:\n\
               \x20   xs: List[int] = [3, 1, 2]\n\
               \x20   ys = sorted(xs, key=lambda v: 0 - v)\n\
               \x20   return ys[0] * 100 + ys[1] * 10 + ys[2]\n";
    assert_eq!(call_i32(src, "arithmetic"), 13);
    assert_eq!(call_i32(src, "capture"), 15);
    assert_eq!(call_i32(src, "sort_key"), 321); // descending
}

/// A bare `list` or `dict` annotation says nothing about the elements, so
/// through a parameter or return value they are held as untyped words, and a
/// string lost its length on the way (#116): runtime strings returned through
/// `-> list` stopped deduplicating as dict keys (3 where CPython has 2), and
/// `len(xs[0])` read a string's bytes as an integer. Only word-shaped values
/// (ints, bools, None) pass through a bare annotation now; anything else is
/// refused with a hint, and the parameterised forms keep working.
#[test]
fn a_bare_collection_annotation_passes_only_words() {
    let returned = "def words() -> list:\n\
                    \x20   s = \"a b a\"\n\
                    \x20   return s.split(\" \")\n\
                    \n\
                    def dedup() -> int:\n\
                    \x20   d = {}\n\
                    \x20   for w in words():\n\
                    \x20       d[w] = 1\n\
                    \x20   return len(d)\n";
    let err = try_compile(returned).expect_err("strings through '-> list' must be refused");
    assert!(
        err.contains("List[str]"),
        "expected an annotation hint, got: {err}"
    );

    let passed = "def first_len(xs: list) -> int:\n\
                  \x20   return len(xs[0])\n\
                  \n\
                  def run() -> int:\n\
                  \x20   return first_len([\"abc\", \"d\"])\n";
    let err = try_compile(passed).expect_err("strings into 'xs: list' must be refused");
    assert!(err.contains("argument 1 of first_len()"), "got: {err}");

    let ints = "def total(xs: list) -> int:\n\
                \x20   t = 0\n\
                \x20   for x in xs:\n\
                \x20       t += x\n\
                \x20   return t\n\
                \n\
                def run() -> int:\n\
                \x20   return total([1, 2, 3])\n";
    assert_eq!(call_i32(ints, "run"), 6);

    let parameterised = "from typing import Dict, List\n\
                         \n\
                         def make() -> List[str]:\n\
                         \x20   s = \"a b a\"\n\
                         \x20   return s.split(\" \")\n\
                         \n\
                         def f() -> int:\n\
                         \x20   d: Dict[str, int] = {}\n\
                         \x20   for w in make():\n\
                         \x20       d[w] = 1\n\
                         \x20   return len(d)\n";
    assert_eq!(call_i32(parameterised, "f"), 2);
}

/// A base method calling `self.kind()` reaches the subclass's override, the
/// plain template-method pattern. Dispatch used to be static everywhere, so
/// `Media.describe()` reached `Media.kind()` on a `Video` and answered
/// "media:b" while reporting success. This test pinned that wrong answer until
/// the vtable landed.
#[test]
fn an_inherited_method_reaches_the_subclass_override() {
    let src = "class Media:\n\
               \x20   def __init__(self, name: str):\n\
               \x20       self.name = name\n\
               \n\
               \x20   def kind(self) -> str:\n\
               \x20       return \"media\"\n\
               \n\
               \x20   def describe(self) -> str:\n\
               \x20       return self.kind() + \":\" + self.name\n\
               \n\
               \n\
               class Video(Media):\n\
               \x20   def kind(self) -> str:\n\
               \x20       return \"video\"\n\
               \n\
               \n\
               def inherited() -> str:\n\
               \x20   v: Video = Video(\"b\")\n\
               \x20   return v.describe()\n\
               \n\
               def direct() -> str:\n\
               \x20   v: Video = Video(\"b\")\n\
               \x20   return v.kind()\n";
    assert_eq!(call_str(src, "direct"), "video");
    assert_eq!(call_str(src, "inherited"), "video:b");
}

// ---------------------------------------------------------------------------
// The earlier round: methods that were stubs on a runtime receiver
// ---------------------------------------------------------------------------
//
// Every string method was a no-op, a constant, or garbage when its receiver
// was a variable rather than a literal, while reporting success. A *constant*
// receiver folded correctly during lowering, which is exactly why no feature
// test caught any of it: the tests all used literals. Each test below reads
// through a variable on purpose.

/// The case and trim transforms. `"ALPHA".lower()` on a variable answered
/// `"ALPHA"`, and `strip` with an argument popped the receiver's own
/// `(offset, length)` pair and emitted a module that did not validate.
#[test]
fn runtime_string_transforms_transform() {
    let src = "def cases() -> str:\n\
               \x20   w = \"aLPha bEta\"\n\
               \x20   return w.upper() + \"|\" + w.lower() + \"|\" + w.capitalize() + \"|\" + w.title()\n\
               \n\
               def trims() -> str:\n\
               \x20   w = \"  hi  \"\n\
               \x20   p = \"..xy..\"\n\
               \x20   return \"[\" + w.strip() + \"][\" + w.lstrip() + \"][\" + w.rstrip() + \"][\" + p.strip(\".\") + \"][\" + p.lstrip(\".\") + \"][\" + p.rstrip(\".\") + \"]\"\n";
    assert_eq!(
        call_str(src, "cases"),
        "ALPHA BETA|alpha beta|Alpha beta|Alpha Beta"
    );
    assert_eq!(call_str(src, "trims"), "[hi][hi  ][  hi][xy][xy..][..xy]");
}

/// The search and predicate methods, which answered -1, 0, and false whatever
/// the receiver held.
#[test]
fn runtime_string_searches_and_predicates_answer() {
    let src = "def searches() -> int:\n\
               \x20   w = \"banana\"\n\
               \x20   n = w.find(\"na\") * 1000\n\
               \x20   n = n + w.count(\"na\") * 100\n\
               \x20   if w.startswith(\"ban\"):\n\
               \x20       n = n + 10\n\
               \x20   if w.endswith(\"na\"):\n\
               \x20       n = n + 1\n\
               \x20   return n\n\
               \n\
               def predicates() -> int:\n\
               \x20   d = \"123\"\n\
               \x20   a = \"abc\"\n\
               \x20   s = \"  \"\n\
               \x20   n = 0\n\
               \x20   if d.isdigit():\n\
               \x20       n = n + 1\n\
               \x20   if a.isalpha():\n\
               \x20       n = n + 2\n\
               \x20   if s.isspace():\n\
               \x20       n = n + 4\n\
               \x20   if a.isalnum():\n\
               \x20       n = n + 8\n\
               \x20   if a.islower():\n\
               \x20       n = n + 16\n\
               \x20   if d.isupper():\n\
               \x20       n = n + 32\n\
               \x20   return n\n";
    // "banana".find("na") is 2 and .count("na") is 2; both prefix tests hold.
    assert_eq!(call_i32(src, "searches"), 2211);
    // Every predicate but `isupper` on digits, which Python answers False for.
    assert_eq!(call_i32(src, "predicates"), 31);
}

/// `split`/`join`/`replace` and the layout methods. `",".join(parts)` answered
/// the separator alone, `split` returned a region whose length word was
/// garbage, and `replace`/`ljust`/`rjust`/`center` returned the input.
#[test]
fn runtime_string_split_join_replace_and_layout() {
    let src = "def splits() -> str:\n\
               \x20   w = \"a,b,c\"\n\
               \x20   return \"-\".join(w.split(\",\"))\n\
               \n\
               def replaced() -> str:\n\
               \x20   w = \"aXbXc\"\n\
               \x20   return w.replace(\"X\", \"--\")\n\
               \n\
               def layout() -> str:\n\
               \x20   w = \"ab\"\n\
               \x20   return \"[\" + w.ljust(5) + \"][\" + w.rjust(5) + \"][\" + w.center(6) + \"]\"\n";
    assert_eq!(call_str(src, "splits"), "a-b-c");
    assert_eq!(call_str(src, "replaced"), "a--b--c");
    assert_eq!(call_str(src, "layout"), "[ab   ][   ab][  ab  ]");
}

/// `.format()` returned the empty string. It lowers to the same concatenation
/// chain an f-string does now, and takes automatic and positional fields.
#[test]
fn str_format_interpolates_runtime_values() {
    let src = "def automatic(n: int) -> str:\n\
               \x20   return \"{} of {}\".format(n, 10)\n\
               \n\
               def positional(n: int) -> str:\n\
               \x20   return \"{0}-{0}\".format(n)\n";
    assert_eq!(call_str_1(src, "automatic", 3), "3 of 10");
    assert_eq!(call_str_1(src, "positional", 7), "7-7");
}

// ---------------------------------------------------------------------------
// The earlier round: containers
// ---------------------------------------------------------------------------

/// `in` answered a constant `False` for anything a dict, tuple, or string
/// actually held: only lists and sets were considered searchable.
#[test]
fn membership_searches_every_container() {
    let src = "from typing import Dict, List, Tuple\n\
               \n\
               def f() -> int:\n\
               \x20   d: Dict[str, int] = {\"a\": 1}\n\
               \x20   t: Tuple[int, int] = (4, 5)\n\
               \x20   xs: List[int] = [7]\n\
               \x20   text = \"hello\"\n\
               \x20   n = 0\n\
               \x20   if \"a\" in d:\n\
               \x20       n = n + 1\n\
               \x20   if \"z\" in d:\n\
               \x20       n = n + 2\n\
               \x20   if 5 in t:\n\
               \x20       n = n + 4\n\
               \x20   if 7 in xs:\n\
               \x20       n = n + 8\n\
               \x20   if \"ell\" in text:\n\
               \x20       n = n + 16\n\
               \x20   if \"zz\" in text:\n\
               \x20       n = n + 32\n\
               \x20   return n\n";
    // Present: the dict key, the tuple member, the list member, the substring.
    assert_eq!(call_i32(src, "f"), 29);
}

/// An empty collection answered `True`, because the test read the region
/// pointer, which is never null, rather than the count.
#[test]
fn empty_containers_are_falsy() {
    let src = "from typing import Dict, List\n\
               \n\
               def f() -> int:\n\
               \x20   xs: List[int] = []\n\
               \x20   d: Dict[str, int] = {}\n\
               \x20   n = 0\n\
               \x20   if xs:\n\
               \x20       n = n + 1\n\
               \x20   if d:\n\
               \x20       n = n + 2\n\
               \x20   if not xs:\n\
               \x20       n = n + 4\n\
               \x20   return n\n\
               \n\
               def non_empty() -> int:\n\
               \x20   xs: List[int] = [0]\n\
               \x20   if xs:\n\
               \x20       return 1\n\
               \x20   return 0\n";
    assert_eq!(call_i32(src, "f"), 4);
    // A list holding one falsy element is itself truthy, as in Python.
    assert_eq!(call_i32(src, "non_empty"), 1);
}

/// `for k in d` was implemented for lists and strings only, so a dict fell
/// through to a branch walking it at the wrong width: a three-key dict counted
/// 131072 iterations, and a lookup inside the loop trapped.
#[test]
fn iterating_a_dict_walks_its_keys() {
    let src = "from typing import Dict\n\
               \n\
               def f() -> int:\n\
               \x20   d: Dict[str, int] = {\"a\": 1, \"b\": 2, \"c\": 3}\n\
               \x20   n = 0\n\
               \x20   for k in d:\n\
               \x20       n = n + d[k]\n\
               \x20   return n\n";
    assert_eq!(call_i32(src, "f"), 6);
}

/// Dicts had no method arm at all, so `get`, `keys`, `values`, and `items`
/// were all reported unsupported. `.items()` is a value now, not only
/// something a `for` loop can desugar.
#[test]
fn dict_methods_answer() {
    let src = "from typing import Dict\n\
               \n\
               def gets() -> int:\n\
               \x20   d: Dict[str, int] = {\"a\": 1}\n\
               \x20   return d.get(\"a\", 0) * 100 + d.get(\"zz\", 7)\n\
               \n\
               def views() -> int:\n\
               \x20   d: Dict[str, int] = {\"a\": 1, \"b\": 2}\n\
               \x20   return len(d.keys()) * 100 + len(d.values()) * 10 + len(d.items())\n";
    // A present key answers its value; a missing one answers the default.
    assert_eq!(call_i32(src, "gets"), 107);
    assert_eq!(call_i32(src, "views"), 222);
}

/// A key built at runtime never matched an equal key already in the dict,
/// because a string slot holds only its blob offset and the slots were
/// compared as words: that is identity, not equality.
#[test]
fn dict_keys_compare_by_content() {
    let src = "from typing import Dict\n\
               \n\
               def f() -> int:\n\
               \x20   d: Dict[str, int] = {}\n\
               \x20   s = \"a b a\"\n\
               \x20   for w in s.split():\n\
               \x20       d[w] = d.get(w, 0) + 1\n\
               \x20   return len(d) * 100 + d[\"a\"]\n";
    assert_eq!(call_i32(src, "f"), 202);
}

/// `sorted()` fell through to the generic builtin path and answered something
/// unrelated to sorting: `sorted([3, 1, 2])[0]` was 2. It sorts a copy now, so
/// the original is untouched, as in Python.
#[test]
fn sorted_sorts_a_copy() {
    let src = "from typing import List\n\
               \n\
               def f() -> int:\n\
               \x20   xs: List[int] = [3, 1, 2]\n\
               \x20   ys = sorted(xs)\n\
               \x20   return ys[0] * 100 + xs[0]\n";
    // ys[0] is 1 and the original still starts with 3.
    assert_eq!(call_i32(src, "f"), 103);
}

/// Indexing a tuple always reported the *first* member's type, so
/// `pairs[0][1]` on a `(int, str)` came back typed `int` and concatenating two
/// of them compiled as integer addition.
#[test]
fn the_index_decides_a_tuple_members_type() {
    let src = "from typing import List, Tuple\n\
               \n\
               def f() -> str:\n\
               \x20   pairs: List[Tuple[int, str]] = [(1, \"a\"), (2, \"b\")]\n\
               \x20   return pairs[0][1] + pairs[1][1]\n";
    assert_eq!(call_str(src, "f"), "ab");
}

// ---------------------------------------------------------------------------
// The earlier round: typing and calls
// ---------------------------------------------------------------------------

/// Python 3's `/` is true division and yields a float. This emitted an integer
/// divide, so `7 / 2` answered 3 and truncated silently wherever the result
/// was used. `//` still floors.
#[test]
fn division_follows_python_3() {
    let src = "def true_division() -> float:\n\
               \x20   return 7 / 2\n\
               \n\
               def floor_division() -> int:\n\
               \x20   return 7 // 2\n";
    assert_eq!(call_f64(src, "true_division"), 3.5);
    assert_eq!(call_i32(src, "floor_division"), 3);
    // CPython returns 3.5 from `-> int` too: annotations convert nothing.
    // This used to truncate to 3; holding the float in an int is refused.
    let err = try_compile("def f() -> int:\n    return 7 / 2\n")
        .expect_err("a float returned through '-> int' must not be truncated");
    assert!(err.contains("truncate"), "got: {err}");
}

/// A string had no companion length local when it arrived as a parameter or
/// was bound by a loop or comprehension target, so reading one pushed a single
/// word where the rest of codegen expects two. `sum(len(w) for w in words)`
/// answered garbage, and a method on a loop variable was rejected.
#[test]
fn a_string_keeps_its_length_through_every_binding() {
    let src = "from typing import List\n\
               \n\
               def over_a_generator() -> int:\n\
               \x20   words: List[str] = [\"a\", \"bb\", \"ccc\"]\n\
               \x20   return sum(len(w) for w in words)\n\
               \n\
               def loop_target() -> str:\n\
               \x20   xs: List[str] = [\"ab\", \"cd\"]\n\
               \x20   out = \"\"\n\
               \x20   for w in xs:\n\
               \x20       out = out + w.upper()\n\
               \x20   return out\n\
               \n\
               def comprehension_target() -> str:\n\
               \x20   xs: List[str] = [\"ab\", \"cd\"]\n\
               \x20   ups: List[str] = [w.upper() for w in xs]\n\
               \x20   return ups[0] + ups[1]\n";
    assert_eq!(call_i32(src, "over_a_generator"), 6);
    assert_eq!(call_str(src, "loop_target"), "ABCD");
    assert_eq!(call_str(src, "comprehension_target"), "ABCD");
}

/// A comprehension over a call did not consult the callee's declared return
/// type, so a string member rendered as its pointer inside an f-string.
#[test]
fn a_comprehension_over_a_call_binds_typed_targets() {
    let src = "from typing import List, Tuple\n\
               \n\
               def pairs() -> List[Tuple[int, str]]:\n\
               \x20   out: List[Tuple[int, str]] = []\n\
               \x20   out.append((1, \"a\"))\n\
               \x20   out.append((2, \"b\"))\n\
               \x20   return out\n\
               \n\
               def f() -> str:\n\
               \x20   lines: List[str] = [f\"{w}:{c}\" for c, w in pairs()]\n\
               \x20   return lines[0] + \",\" + lines[1]\n";
    assert_eq!(call_str(src, "f"), "a:1,b:2");
}

/// Only a call's positional arguments were read, so a keyword argument reached
/// codegen as if it had never been written: `xs.sort(reverse=True)` arrived as
/// a bare `sort()` and would have sorted the wrong way round without saying
/// so. `sort`'s `reverse` is honoured; every other keyword is refused.
#[test]
fn keyword_arguments_are_honoured_or_refused() {
    let honoured = "from typing import List\n\
                    \n\
                    def f() -> int:\n\
                    \x20   xs: List[int] = [1, 3, 2]\n\
                    \x20   xs.sort(reverse=True)\n\
                    \x20   return xs[0] * 100 + xs[1] * 10 + xs[2]\n";
    assert_eq!(call_i32(honoured, "f"), 321);

    let refused = "from typing import List\n\
                   \n\
                   def f() -> int:\n\
                   \x20   xs: List[int] = [1]\n\
                   \x20   return sorted(xs, bogus=1)[0]\n";
    let err = try_compile(refused).expect_err("an unknown keyword must be rejected");
    assert!(
        err.contains("bogus"),
        "expected the keyword to be named, got: {err}"
    );
}

/// Merged modules share one flat namespace, so two files defining the same
/// function name cannot both be kept. The second used to be dropped with a
/// warning while the build reported success, and every call to either one
/// reached the first: `alpha.rate()` and `beta.rate()` both answered alpha's.
#[test]
fn two_modules_with_the_same_function_name_are_refused() {
    let alpha = "def rate() -> int:\n\
                 \x20   return 1\n";
    let beta = "def rate() -> int:\n\
                \x20   return 2\n";
    let err = try_compile_multi(&[("alpha.py", alpha), ("beta.py", beta)])
        .expect_err("a duplicate function name must fail the build");
    assert!(
        err.contains("rate") && err.contains("beta.py"),
        "expected the name and the second file, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Decorators that were accepted and never applied (#120)
// ---------------------------------------------------------------------------

/// `@functools.singledispatch` dispatches on the first argument's static type:
/// the exact registration first, then `int` for a `bool` (Python's `bool` is
/// an `int`), then the nearest base class with an arm, then the base
/// function. The decorator used to be dropped, so every call reached the
/// base implementation and `kind("hi")` answered `kind(5)`'s value.
#[test]
fn singledispatch_picks_the_registered_implementation() {
    let src = "from functools import singledispatch\n\
               \n\
               class A:\n\
               \x20   def __init__(self):\n\
               \x20       self.v = 0\n\
               \n\
               class B(A):\n\
               \x20   def __init__(self):\n\
               \x20       self.v = 1\n\
               \n\
               @singledispatch\n\
               def kind(x: int) -> int:\n\
               \x20   return 1\n\
               \n\
               @kind.register\n\
               def _(x: str) -> int:\n\
               \x20   return 2 + len(x)\n\
               \n\
               @kind.register(float)\n\
               def _(x) -> int:\n\
               \x20   return 7\n\
               \n\
               @kind.register\n\
               def _(x: A) -> int:\n\
               \x20   return 9\n\
               \n\
               def by_type() -> int:\n\
               \x20   s = \"hi\"\n\
               \x20   return kind(s) * 1000 + kind(5) * 100 + kind(2.5) * 10 + kind(True)\n\
               \n\
               def by_base_class() -> int:\n\
               \x20   b = B()\n\
               \x20   return kind(b)\n";
    assert_eq!(call_i32(src, "by_type"), 4171);
    assert_eq!(call_i32(src, "by_base_class"), 9);
}

/// A dispatch that cannot be decided statically is refused rather than sent
/// to the base function, and a registration the compiler cannot type is
/// refused at lowering.
#[test]
fn singledispatch_refuses_what_it_cannot_decide() {
    let untyped_call = "from functools import singledispatch\n\
                        \n\
                        @singledispatch\n\
                        def kind(x: int) -> int:\n\
                        \x20   return 1\n\
                        \n\
                        @kind.register\n\
                        def _(x: str) -> int:\n\
                        \x20   return 2\n\
                        \n\
                        def g(v):\n\
                        \x20   return kind(v)\n";
    let err = try_compile(untyped_call).expect_err("an untyped dispatch argument must be refused");
    assert!(
        err.contains("cannot dispatch 'kind'"),
        "expected the dispatch to be named, got: {err}"
    );

    let untyped_arm = "from functools import singledispatch\n\
                       \n\
                       @singledispatch\n\
                       def kind(x: int) -> int:\n\
                       \x20   return 1\n\
                       \n\
                       @kind.register\n\
                       def _(x) -> int:\n\
                       \x20   return 2\n";
    let err = try_compile(untyped_arm).expect_err("an untyped register() arm must be refused");
    assert!(
        err.contains("kind.register") && err.contains("annotate"),
        "expected the registration and a hint, got: {err}"
    );
}

/// `@functools.total_ordering` derives the three ordering methods the class
/// leaves out from the one it defines, spelled the way CPython spells them.
/// It used to be ignored, and `a > b` on the instances compared their heap
/// pointers, so the answer was allocation order.
#[test]
fn total_ordering_derives_the_missing_comparisons() {
    let from_lt = "from functools import total_ordering\n\
                   \n\
                   @total_ordering\n\
                   class N:\n\
                   \x20   def __init__(self, v: int):\n\
                   \x20       self.v = v\n\
                   \x20   def __eq__(self, other) -> bool:\n\
                   \x20       return self.v == other.v\n\
                   \x20   def __lt__(self, other) -> bool:\n\
                   \x20       return self.v < other.v\n\
                   \n\
                   def f() -> int:\n\
                   \x20   a = N(5)\n\
                   \x20   b = N(3)\n\
                   \x20   c = N(5)\n\
                   \x20   r = 0\n\
                   \x20   if a > b:\n\
                   \x20       r += 1\n\
                   \x20   if a >= c:\n\
                   \x20       r += 10\n\
                   \x20   if b <= a:\n\
                   \x20       r += 100\n\
                   \x20   if a <= b:\n\
                   \x20       r += 1000\n\
                   \x20   if c > a:\n\
                   \x20       r += 10000\n\
                   \x20   return r\n";
    assert_eq!(call_i32(from_lt, "f"), 111);

    // Rooted at `__ge__`, with the default identity `__eq__`.
    let from_ge = "from functools import total_ordering\n\
                   \n\
                   @total_ordering\n\
                   class N:\n\
                   \x20   def __init__(self, v: int):\n\
                   \x20       self.v = v\n\
                   \x20   def __ge__(self, other) -> bool:\n\
                   \x20       return self.v >= other.v\n\
                   \n\
                   def f() -> int:\n\
                   \x20   a = N(5)\n\
                   \x20   b = N(3)\n\
                   \x20   r = 0\n\
                   \x20   if a > b:\n\
                   \x20       r += 1\n\
                   \x20   if b < a:\n\
                   \x20       r += 10\n\
                   \x20   if a <= b:\n\
                   \x20       r += 100\n\
                   \x20   if a <= a:\n\
                   \x20       r += 1000\n\
                   \x20   return r\n";
    assert_eq!(call_i32(from_ge, "f"), 1011);

    let no_root = "from functools import total_ordering\n\
                   \n\
                   @total_ordering\n\
                   class N:\n\
                   \x20   def __init__(self, v: int):\n\
                   \x20       self.v = v\n";
    let err = try_compile(no_root).expect_err("total_ordering needs a root comparison");
    assert!(
        err.contains("__lt__, __le__, __gt__, __ge__"),
        "expected the required methods to be listed, got: {err}"
    );
}

/// Ordering between instances dispatches to the rich comparison method, the
/// left operand's own first and then the right operand's reflection, as
/// CPython does. A user-written `__lt__` used to be ignored entirely (the
/// instance pointers were compared), and a class with no ordering method at
/// all, which CPython refuses with `TypeError`, compared the same way.
#[test]
fn instance_ordering_dispatches_to_the_dunder_or_is_refused() {
    let src = "class N:\n\
               \x20   def __init__(self, v: int):\n\
               \x20       self.v = v\n\
               \x20   def __lt__(self, other) -> bool:\n\
               \x20       return self.v < other.v\n\
               \n\
               class M:\n\
               \x20   def __init__(self, v: int):\n\
               \x20       self.v = v\n\
               \x20   def __gt__(self, other: \"N\") -> bool:\n\
               \x20       return self.v > other.v\n\
               \n\
               def f() -> int:\n\
               \x20   a = N(5)\n\
               \x20   b = N(3)\n\
               \x20   m = M(9)\n\
               \x20   r = 0\n\
               \x20   if b < a:\n\
               \x20       r += 1\n\
               \x20   if a < m:\n\
               \x20       r += 10\n\
               \x20   if a < b:\n\
               \x20       r += 100\n\
               \x20   return r\n";
    assert_eq!(call_i32(src, "f"), 11);

    let none = "class N:\n\
                \x20   def __init__(self, v: int):\n\
                \x20       self.v = v\n\
                \n\
                def f() -> int:\n\
                \x20   if N(3) < N(5):\n\
                \x20       return 1\n\
                \x20   return 0\n";
    let err = try_compile(none).expect_err("ordering without a dunder must be refused");
    assert!(
        err.contains("'<' not supported between instances of 'N' and 'N'"),
        "expected CPython's message, got: {err}"
    );

    let scalar = "class N:\n\
                  \x20   def __init__(self, v: int):\n\
                  \x20       self.v = v\n\
                  \n\
                  def f() -> int:\n\
                  \x20   if N(3) < 5:\n\
                  \x20       return 1\n\
                  \x20   return 0\n";
    let err = try_compile(scalar).expect_err("ordering against a scalar must be refused");
    assert!(
        err.contains("'N' and 'int'"),
        "expected both operand types, got: {err}"
    );
}

/// The caching decorators change nothing a compiled module can observe, so
/// they are accepted; every other decorator the compiler does not implement
/// is refused, on functions, methods, and classes alike. Each of these used to
/// be dropped silently: `@cached_property` read as a plain method whose
/// attribute access answered 0.
#[test]
fn unimplemented_decorators_are_refused_and_caching_ones_accepted() {
    let cached = "from functools import lru_cache, cache\n\
                  \n\
                  @lru_cache(maxsize=None)\n\
                  def fib(n: int) -> int:\n\
                  \x20   if n < 2:\n\
                  \x20       return n\n\
                  \x20   return fib(n - 1) + fib(n - 2)\n\
                  \n\
                  @cache\n\
                  def twice(n: int) -> int:\n\
                  \x20   return n * 2\n\
                  \n\
                  def f() -> int:\n\
                  \x20   return twice(fib(10))\n";
    assert_eq!(call_i32(cached, "f"), 110);

    let cases: [(&str, &str); 3] = [
        (
            "import functools\n\
             \n\
             @functools.partial\n\
             def g(x: int) -> int:\n\
             \x20   return x + 1\n",
            "'@functools.partial' on function 'g'",
        ),
        (
            "import contextlib\n\
             \n\
             class N:\n\
             \x20   def __init__(self, v: int):\n\
             \x20       self.v = v\n\
             \x20   @contextlib.contextmanager\n\
             \x20   def d(self) -> int:\n\
             \x20       return self.v * 2\n",
            // `contextlib.contextmanager` is not implemented, so the
            // decorator is refused by name.
            "decorator '@contextlib.contextmanager' on method 'N.d' is not supported",
        ),
        (
            "def deco(cls):\n\
             \x20   return cls\n\
             \n\
             @deco\n\
             class N:\n\
             \x20   def __init__(self, v: int):\n\
             \x20       self.v = v\n",
            "'@deco' on class 'N'",
        ),
    ];
    for (src, expected) in cases {
        let err = try_compile(src).expect_err("an unimplemented decorator must be refused");
        assert!(
            err.contains(expected),
            "expected {expected:?} in the error, got: {err}"
        );
    }
}

/// A call to a name that is neither a compiled function nor a builtin the
/// compiler implements pushed a 0 and reported success, so `reduce(add, xs)`,
/// `partial(add, 10)`, `divmod(7, 2)`, and a misspelled function name all
/// answered 0. It names the callee now. (`abs()`, `reduce()`, and `partial()`
/// were on this list until they were implemented.)
#[test]
fn a_call_to_an_unknown_function_is_refused() {
    let cases: [&str; 3] = [
        "from random import choices\n\
         \n\
         def f() -> int:\n\
         \x20   return choices([1, 2, 3])[0]\n",
        "def f() -> int:\n\
         \x20   return len(memoryview(b\"ab\"))\n",
        "def total(a: int) -> int:\n\
         \x20   return a\n\
         \n\
         def f() -> int:\n\
         \x20   return totl(3)\n",
    ];
    for (src, name) in cases.iter().zip([
        "'random.choices()'",
        "call to 'memoryview'",
        "call to 'totl'",
    ]) {
        let err = try_compile(src).expect_err("an unknown callee must be refused");
        assert!(
            err.contains(name),
            "expected {name} to be named, got: {err}"
        );
    }
}

/// An attribute read through a value whose type is not known (an unannotated
/// parameter, most often) answered 0 and reported success, which is what
/// left `def __lt__(self, other): return self.v < other.v` comparing against
/// nothing. The rich comparison methods now type an unannotated `other` as
/// the class; everywhere else the read is refused with a hint, and a field
/// the class does not have is refused too.
#[test]
fn attribute_reads_through_untyped_values_are_refused() {
    let dunder = "class N:\n\
                  \x20   def __init__(self, v: int):\n\
                  \x20       self.v = v\n\
                  \x20   def __eq__(self, other) -> bool:\n\
                  \x20       return self.v == other.v\n\
                  \n\
                  def f() -> int:\n\
                  \x20   if N(4) == N(4):\n\
                  \x20       return 1\n\
                  \x20   return 0\n";
    assert_eq!(call_i32(dunder, "f"), 1);

    let untyped = "class N:\n\
                   \x20   def __init__(self, v: int):\n\
                   \x20       self.v = v\n\
                   \n\
                   def val(other) -> int:\n\
                   \x20   return other.v\n\
                   \n\
                   def f() -> int:\n\
                   \x20   return val(N(5))\n";
    // The parameter takes the class its one call passes, as CPython reads
    // the instance it is given.
    assert_eq!(call_i32(untyped, "f"), 5);

    let missing = "class N:\n\
                   \x20   def __init__(self, v: int):\n\
                   \x20       self.v = v\n\
                   \n\
                   def f() -> int:\n\
                   \x20   return N(1).w\n";
    let err = try_compile(missing).expect_err("a missing field must be refused");
    assert!(
        err.contains("'N' has no attribute 'w'"),
        "expected the class and the attribute, got: {err}"
    );
}

/// `list()`, `dict()`, `set()`, and `tuple()` with no argument are the empty
/// literals. They used to fall through to the unknown-call path and answer a
/// null pointer typed as nothing in particular.
#[test]
fn empty_constructors_are_empty_literals() {
    let src = "def f() -> int:\n\
               \x20   xs = list()\n\
               \x20   d = dict()\n\
               \x20   s = set()\n\
               \x20   xs.append(4)\n\
               \x20   xs.append(5)\n\
               \x20   s.add(2)\n\
               \x20   d[1] = 5\n\
               \x20   return len(xs) * 100 + len(d) * 10 + len(s)\n";
    assert_eq!(call_i32(src, "f"), 211);
}

// ---------------------------------------------------------------------------
// List writes stored the value at its own width, not the element's (#123)
// ---------------------------------------------------------------------------

/// Every write into a float collection stores the full f64. A 4-byte integer
/// once landed in an 8-byte float slot and read back as 1.5e-323 (`append`,
/// `extend`) or 1.0000000000000007 (`insert`, item assignment, which overwrote
/// the slot's low half). An int written there is refused now (CPython keeps
/// the int), so the floats are what reach each write path.
#[test]
fn writes_into_a_float_collection_store_the_value() {
    let src = "from typing import Dict, List, Set\n\
               \n\
               def by_append() -> float:\n\
               \x20   xs: List[float] = [1.0, 2.0]\n\
               \x20   xs.append(3.0)\n\
               \x20   return xs[2]\n\
               \n\
               def by_insert() -> float:\n\
               \x20   xs: List[float] = [10.0]\n\
               \x20   xs.insert(0, 4.0)\n\
               \x20   return xs[0]\n\
               \n\
               def by_subscript() -> float:\n\
               \x20   xs: List[float] = [1.0, 2.0]\n\
               \x20   xs[0] = 3.0\n\
               \x20   return xs[0]\n\
               \n\
               def by_dict_value() -> float:\n\
               \x20   d: Dict[int, float] = {1: 1.0}\n\
               \x20   d[2] = 3.0\n\
               \x20   return d[2]\n\
               \n\
               def by_set_add() -> int:\n\
               \x20   s: Set[float] = {1.0}\n\
               \x20   s.add(3.0)\n\
               \x20   if 3.0 in s:\n\
               \x20       return 1\n\
               \x20   return 0\n";
    assert_eq!(call_f64(src, "by_append"), 3.0);
    assert_eq!(call_f64(src, "by_insert"), 4.0);
    assert_eq!(call_f64(src, "by_subscript"), 3.0);
    assert_eq!(call_f64(src, "by_dict_value"), 3.0);
    assert_eq!(call_i32(src, "by_set_add"), 1);
    for (write, int) in [
        ("xs.append(3.0)", "xs.append(3)"),
        ("xs.insert(0, 4.0)", "xs.insert(0, 4)"),
        ("xs[0] = 3.0", "xs[0] = 3"),
        ("d[2] = 3.0", "d[2] = 3"),
        ("s.add(3.0)", "s.add(3)"),
    ] {
        let err = try_compile(&src.replace(write, int)).expect_err(int);
        assert!(
            err.contains("is stored where 'float' is declared"),
            "{int}: {err}"
        );
    }
}

/// An int that reaches a float collection through a local, a call, or a
/// parameter is refused, as a literal is. Once it was stored at an int's
/// width: an unannotated local was typed only from its annotation, so the
/// value came out an int whatever the destination asked for.
#[test]
fn an_int_arriving_through_a_variable_is_refused_by_a_float_collection() {
    let header = "from typing import List\n\ndef plain(n: int) -> int:\n    return n\n\n";
    for body in [
        "def f() -> float:\n    n = 3\n    xs: List[float] = [1.0]\n    xs.append(n)\n    return xs[1]\n",
        "def f() -> float:\n    xs: List[float] = [1.0]\n    xs.append(plain(4))\n    return xs[1]\n",
        "def f(n: int) -> float:\n    xs: List[float] = [1.0]\n    xs[0] = n\n    return xs[0]\n",
    ] {
        let err = try_compile(&format!("{header}{body}")).expect_err(body);
        assert!(
            err.contains("an int is stored where 'float' is declared"),
            "{body}: {err}"
        );
    }
    let converted = format!(
        "{header}def f() -> float:\n    n = 3\n    xs: List[float] = [1.0]\n    xs.append(float(n))\n    return xs[1]\n"
    );
    assert_eq!(call_f64(&converted, "f"), 3.0);
}

/// A write the compiler cannot make good on is refused rather than stored at
/// the wrong width: a float into an int collection (CPython keeps the 2.5; an
/// int slot cannot, and truncating would lose it), a value of unknown type
/// into a float collection, and an `extend` between lists read at different
/// widths. A float appended to an empty list types the list instead.
#[test]
fn writes_that_cannot_be_made_good_on_are_refused() {
    // An empty list takes the type of what is first appended to it, so a
    // float appended there is held and read at its width, CPython's answer.
    assert_eq!(
        call_f64(
            "def f() -> float:\n\
             \x20   xs = []\n\
             \x20   xs.append(2.5)\n\
             \x20   return xs[0]\n",
            "f"
        ),
        2.5
    );
    let cases: [(&str, &str); 3] = [
        (
            "from typing import List\n\
             \n\
             def f() -> int:\n\
             \x20   xs: List[int] = [1]\n\
             \x20   xs.append(2.5)\n\
             \x20   return xs[1]\n",
            "truncate",
        ),
        (
            "from typing import List\n\
             \n\
             def g():\n\
             \x20   return 3\n\
             \n\
             def f() -> float:\n\
             \x20   xs: List[float] = [1.0]\n\
             \x20   xs.append(g())\n\
             \x20   return xs[1]\n",
            "unknown type into a collection of floats",
        ),
        (
            "from typing import List\n\
             \n\
             def f() -> float:\n\
             \x20   xs: List[float] = [1.0]\n\
             \x20   ys: List[int] = [3]\n\
             \x20   xs.extend(ys)\n\
             \x20   return xs[1]\n",
            "different widths",
        ),
    ];
    for (src, expected) in cases {
        let err = try_compile(src).expect_err("a write at the wrong width must be refused");
        assert!(
            err.contains(expected),
            "expected {expected:?} in the error, got: {err}"
        );
    }
}

/// The paths that were already right stay right: same-width writes of every
/// element type, and an `extend` between two lists read at the same width.
#[test]
fn same_width_writes_are_unaffected() {
    let src = "from typing import List\n\
               \n\
               def ints() -> int:\n\
               \x20   xs: List[int] = []\n\
               \x20   xs.append(7)\n\
               \x20   xs.insert(0, 4)\n\
               \x20   xs[1] = 9\n\
               \x20   return xs[0] * 10 + xs[1]\n\
               \n\
               def floats() -> float:\n\
               \x20   xs: List[float] = []\n\
               \x20   xs.append(1.5)\n\
               \x20   xs.insert(0, 2.5)\n\
               \x20   xs[1] = 3.5\n\
               \x20   return xs[0] + xs[1]\n\
               \n\
               def strings() -> int:\n\
               \x20   xs: List[str] = []\n\
               \x20   xs.append(\"ab\")\n\
               \x20   return len(xs[0])\n\
               \n\
               def extended() -> float:\n\
               \x20   xs: List[float] = [1.0]\n\
               \x20   ys: List[float] = [3.0]\n\
               \x20   xs.extend(ys)\n\
               \x20   return xs[1]\n";
    assert_eq!(call_i32(src, "ints"), 49);
    assert_eq!(call_f64(src, "floats"), 6.0);
    assert_eq!(call_i32(src, "strings"), 2);
    assert_eq!(call_f64(src, "extended"), 3.0);
}

// ---------------------------------------------------------------------------
// Overrides reached through a base method (virtual dispatch)
// ---------------------------------------------------------------------------

/// The override is found through every route an instance can be reached by: a
/// `self` call inside a base method, a variable declared as the base, a
/// parameter declared as the base, and an element of a list of the base. All
/// four used to answer with the base's implementation.
#[test]
fn an_override_is_reached_through_every_route() {
    let src = "from typing import List\n\
               \n\
               class A:\n\
               \x20   def k(self) -> int:\n\
               \x20       return 1\n\
               \x20   def via_self(self) -> int:\n\
               \x20       return self.k()\n\
               \n\
               class B(A):\n\
               \x20   def k(self) -> int:\n\
               \x20       return 2\n\
               \n\
               class C(B):\n\
               \x20   pass\n\
               \n\
               def through_a_parameter(a: A) -> int:\n\
               \x20   return a.k()\n\
               \n\
               def by_self() -> int:\n\
               \x20   return A().via_self() * 100 + B().via_self() * 10 + C().via_self()\n\
               \n\
               def by_parameter() -> int:\n\
               \x20   a = through_a_parameter(A())\n\
               \x20   b = through_a_parameter(B())\n\
               \x20   c = through_a_parameter(C())\n\
               \x20   return a * 100 + b * 10 + c\n\
               \n\
               def by_variable() -> int:\n\
               \x20   v: A = B()\n\
               \x20   return v.k()\n\
               \n\
               def by_list_element() -> int:\n\
               \x20   xs: List[A] = [A(), B(), C()]\n\
               \x20   total = 0\n\
               \x20   for x in xs:\n\
               \x20       total = total * 10 + x.k()\n\
               \x20   return total\n";
    // C inherits B's override, so every route answers 1, 2, 2 in turn.
    assert_eq!(call_i32(src, "by_self"), 122);
    assert_eq!(call_i32(src, "by_parameter"), 122);
    assert_eq!(call_i32(src, "by_variable"), 2);
    assert_eq!(call_i32(src, "by_list_element"), 122);
}

/// A `@property` getter and `__eq__` dispatch on the runtime class too: both
/// are reached from a base method (or the `==` operator) holding the base's
/// static type, so both had the same defect.
#[test]
fn overridden_properties_and_eq_dispatch_on_the_runtime_class() {
    let property = "class A:\n\
                    \x20   def __init__(self, v: int):\n\
                    \x20       self.v = v\n\
                    \x20   @property\n\
                    \x20   def scale(self) -> int:\n\
                    \x20       return 10\n\
                    \x20   def scaled(self) -> int:\n\
                    \x20       return self.v * self.scale\n\
                    \n\
                    class B(A):\n\
                    \x20   @property\n\
                    \x20   def scale(self) -> int:\n\
                    \x20       return 20\n\
                    \n\
                    def f() -> int:\n\
                    \x20   return A(2).scaled() * 1000 + B(2).scaled()\n";
    assert_eq!(call_i32(property, "f"), 20040);

    let equality = "class A:\n\
                    \x20   def __init__(self, v: int):\n\
                    \x20       self.v = v\n\
                    \x20   def __eq__(self, other) -> bool:\n\
                    \x20       return False\n\
                    \n\
                    class B(A):\n\
                    \x20   def __eq__(self, other) -> bool:\n\
                    \x20       return self.v == other.v\n\
                    \n\
                    def compare(x: A, y: A) -> int:\n\
                    \x20   if x == y:\n\
                    \x20       return 1\n\
                    \x20   return 0\n\
                    \n\
                    def f() -> int:\n\
                    \x20   return compare(B(3), B(3)) * 10 + compare(A(3), A(3))\n";
    assert_eq!(call_i32(equality, "f"), 10);
}

/// What virtual dispatch must not change: `super().method()` is non-virtual in
/// Python, so an override extending its base does not recurse; a method
/// nothing overrides keeps its direct call; and an exception raised inside an
/// override still propagates, which the indirect call has to account for
/// itself.
#[test]
fn virtual_dispatch_leaves_the_other_paths_alone() {
    let supered = "class A:\n\
                   \x20   def m(self) -> str:\n\
                   \x20       return \"a\"\n\
                   \n\
                   class B(A):\n\
                   \x20   def m(self) -> str:\n\
                   \x20       return super().m() + \"b\"\n\
                   \n\
                   class C(B):\n\
                   \x20   def m(self) -> str:\n\
                   \x20       return super().m() + \"c\"\n\
                   \n\
                   def f() -> str:\n\
                   \x20   return C().m()\n";
    assert_eq!(call_str(supered, "f"), "abc");

    let not_overridden = "class A:\n\
                          \x20   def m(self) -> int:\n\
                          \x20       return 7\n\
                          \n\
                          class B(A):\n\
                          \x20   def other(self) -> int:\n\
                          \x20       return 1\n\
                          \n\
                          def f() -> int:\n\
                          \x20   return B().m() + A().m()\n";
    assert_eq!(call_i32(not_overridden, "f"), 14);

    let raising = "class A:\n\
                   \x20   def m(self) -> int:\n\
                   \x20       return 1\n\
                   \n\
                   class B(A):\n\
                   \x20   def m(self) -> int:\n\
                   \x20       raise ValueError\n\
                   \n\
                   def call(a: A) -> int:\n\
                   \x20   return a.m()\n\
                   \n\
                   def caught() -> int:\n\
                   \x20   try:\n\
                   \x20       return call(B())\n\
                   \x20   except ValueError:\n\
                   \x20       return 42\n\
                   \n\
                   def not_raised() -> int:\n\
                   \x20   try:\n\
                   \x20       return call(A())\n\
                   \x20   except ValueError:\n\
                   \x20       return 42\n";
    assert_eq!(call_i32(raising, "caught"), 42);
    assert_eq!(call_i32(raising, "not_raised"), 1);
}

/// Every implementation of an overridden name is reached through one indirect
/// call, which names a single WebAssembly signature, so an override that
/// changes the parameters or the return type is refused. Python allows it;
/// dispatching it here would trap at the call with nothing useful said.
#[test]
fn an_override_with_a_different_signature_is_refused() {
    let arity = "class A:\n\
                 \x20   def m(self) -> int:\n\
                 \x20       return 1\n\
                 \n\
                 class B(A):\n\
                 \x20   def m(self, k: int) -> int:\n\
                 \x20       return k\n\
                 \n\
                 def f() -> int:\n\
                 \x20   return A().m()\n";
    let err = try_compile(arity).expect_err("a different arity must be refused");
    assert!(
        err.contains("'B.m' overrides 'A.m'"),
        "expected both methods named, got: {err}"
    );

    let returns = "class A:\n\
                   \x20   def m(self) -> int:\n\
                   \x20       return 1\n\
                   \n\
                   class B(A):\n\
                   \x20   def m(self) -> float:\n\
                   \x20       return 2.0\n\
                   \n\
                   def f() -> int:\n\
                   \x20   return A().m()\n";
    let err = try_compile(returns).expect_err("a different return type must be refused");
    assert!(
        err.contains("same parameter and return types"),
        "expected the hint, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// Program four: a single character of a string, item assignment, and int()
// ---------------------------------------------------------------------------

/// `s[i]` is a real one-character string wherever it goes. It used to be a
/// pointer into the source string, which is right while the value stays on the
/// stack; but a string is narrowed to its offset to fit a word (an argument, a
/// field, a list element, a return value) and its length is recovered from the
/// four bytes before that offset, which for an interior pointer are the
/// preceding characters. Every one of these answered something else, silently.
#[test]
fn a_string_index_is_a_real_string_wherever_it_goes() {
    let src = "from typing import List\n\
               \n\
               class Holder:\n\
               \x20   def __init__(self, t: str):\n\
               \x20       self.t = t\n\
               \n\
               def length(ch: str) -> int:\n\
               \x20   return len(ch)\n\
               \n\
               def is_digit(ch: str) -> int:\n\
               \x20   if ch.isdigit():\n\
               \x20       return 1\n\
               \x20   return 0\n\
               \n\
               def first(s: str) -> str:\n\
               \x20   return s[0]\n\
               \n\
               def as_argument() -> int:\n\
               \x20   s = \"a1\"\n\
               \x20   return length(s[1]) * 10 + is_digit(s[1])\n\
               \n\
               def in_a_field() -> int:\n\
               \x20   s = \"xy\"\n\
               \x20   return len(Holder(s[1]).t)\n\
               \n\
               def in_a_list() -> int:\n\
               \x20   s = \"ab\"\n\
               \x20   xs: List[str] = [s[0], s[1]]\n\
               \x20   return len(xs[0]) + len(xs[1])\n\
               \n\
               def returned() -> int:\n\
               \x20   return len(first(\"hello\"))\n";
    // Before: 1627389952-ish garbage, 2013265920, -905969662, and 5.
    assert_eq!(call_i32(src, "as_argument"), 11);
    assert_eq!(call_i32(src, "in_a_field"), 1);
    assert_eq!(call_i32(src, "in_a_list"), 2);
    assert_eq!(call_i32(src, "returned"), 1);
}

/// `for ch in s` binds each character as a one-character string. It shared the
/// collection loop, which reads a length and a data pointer from a collection
/// header that a string does not have, so it walked unrelated memory.
#[test]
fn iterating_a_string_binds_each_character() {
    let src = "from typing import List\n\
               \n\
               def is_digit(ch: str) -> int:\n\
               \x20   if ch.isdigit():\n\
               \x20       return 1\n\
               \x20   return 0\n\
               \n\
               def digits() -> int:\n\
               \x20   n = 0\n\
               \x20   for ch in \"a1b22\":\n\
               \x20       n += is_digit(ch)\n\
               \x20   return n\n\
               \n\
               def collected() -> int:\n\
               \x20   xs: List[str] = []\n\
               \x20   for ch in \"abc\":\n\
               \x20       xs.append(ch)\n\
               \x20   return len(xs) * 10 + len(xs[2])\n\
               \n\
               def broke_out() -> int:\n\
               \x20   n = 0\n\
               \x20   for ch in \"abcdef\":\n\
               \x20       if ch == \"d\":\n\
               \x20           break\n\
               \x20       n += 1\n\
               \x20   return n\n";
    assert_eq!(call_i32(src, "digits"), 3);
    assert_eq!(call_i32(src, "collected"), 31);
    assert_eq!(call_i32(src, "broke_out"), 3);
}

/// `c[k] = v` with a key or value that does real work. The container pointer
/// and the key sat in scratch locals while the key and the value were emitted,
/// and those expressions use the same scratch locals, so `xs[1] = ys[2]`
/// wrote through whatever the nested index left behind.
#[test]
fn item_assignment_survives_a_key_or_value_that_does_work() {
    let src = "from typing import Dict, List\n\
               \n\
               def value_is_an_index() -> int:\n\
               \x20   xs: List[int] = [0, 0, 0]\n\
               \x20   ys: List[int] = [5, 6, 7]\n\
               \x20   xs[1] = ys[2]\n\
               \x20   return xs[1]\n\
               \n\
               def key_is_an_index() -> int:\n\
               \x20   xs: List[int] = [0, 0, 0]\n\
               \x20   ys: List[int] = [5, 6, 2]\n\
               \x20   xs[ys[2]] = 9\n\
               \x20   return xs[2]\n\
               \n\
               def dict_keys_from_a_string() -> int:\n\
               \x20   d: Dict[str, int] = {}\n\
               \x20   s = \"abab\"\n\
               \x20   i = 0\n\
               \x20   while i < len(s):\n\
               \x20       d[s[i]] = i\n\
               \x20       i += 1\n\
               \x20   return len(d) * 10 + d[\"b\"]\n\
               \n\
               def dict_key_is_a_method_call() -> int:\n\
               \x20   d: Dict[str, int] = {}\n\
               \x20   s = \"ab\"\n\
               \x20   d[s.upper()] = 4\n\
               \x20   return d[\"AB\"]\n";
    assert_eq!(call_i32(src, "value_is_an_index"), 7);
    assert_eq!(call_i32(src, "key_is_an_index"), 9);
    assert_eq!(call_i32(src, "dict_keys_from_a_string"), 23);
    assert_eq!(call_i32(src, "dict_key_is_a_method_call"), 4);
}

/// `int(s)` parses a string the way CPython does, and raises a catchable
/// `ValueError` where CPython does. It used to answer the string's *length*
/// and leave its offset on the stack: `int("12")` was 2, and every argument
/// after it in a call shifted by one.
#[test]
fn int_of_a_string_parses_it() {
    // (source text, CPython's answer, or None for ValueError)
    let cases: [(&str, Option<i32>); 20] = [
        ("12", Some(12)),
        ("345", Some(345)),
        ("  42  ", Some(42)),
        ("-7", Some(-7)),
        ("+9", Some(9)),
        ("1_000", Some(1000)),
        ("0", Some(0)),
        ("007", Some(7)),
        ("\\t8\\n", Some(8)),
        ("", None),
        ("  ", None),
        ("abc", None),
        ("1_", None),
        ("_1", None),
        ("1__0", None),
        ("1.5", None),
        ("12a", None),
        ("-", None),
        ("+ 3", None),
        ("4 5", None),
    ];
    for (text, expected) in cases {
        let src = format!(
            "def f() -> int:\n\
             \x20   s = \"{text}\"\n\
             \x20   try:\n\
             \x20       return int(s)\n\
             \x20   except ValueError:\n\
             \x20       return -999\n"
        );
        assert_eq!(
            call_i32(&src, "f"),
            expected.unwrap_or(-999),
            "int({text:?})"
        );
    }

    // The result composes: before, the stranded offset shifted the call.
    let composed = "class Num:\n\
                    \x20   def __init__(self, v: int):\n\
                    \x20       self.v = v\n\
                    \n\
                    def f() -> int:\n\
                    \x20   return Num(int(\"12\")).v + int(\"30\")\n";
    assert_eq!(call_i32(composed, "f"), 42);

    // The ValueError propagates out of a call, so its callers check for it.
    let propagated = "def parse(s: str) -> int:\n\
                      \x20   return int(s)\n\
                      \n\
                      def f() -> int:\n\
                      \x20   try:\n\
                      \x20       return parse(\"x\")\n\
                      \x20   except ValueError:\n\
                      \x20       return 1\n";
    assert_eq!(call_i32(propagated, "f"), 1);
}

/// `float()` of a string converted the string's length; it parses the
/// string now, correctly rounded. `int()` of a collection or instance is a
/// TypeError in CPython (it passed the pointer through as a number), so it is
/// refused.
#[test]
fn conversions_that_cannot_be_made_good_on_are_refused() {
    let float_of_str = "def f() -> float:\n\
                        \x20   return float(\"2.5\")\n";
    assert_eq!(call_f64(float_of_str, "f"), 2.5);

    let int_of_list = "from typing import List\n\
                       \n\
                       def f() -> int:\n\
                       \x20   xs: List[int] = [1]\n\
                       \x20   return int(xs)\n";
    let err = try_compile(int_of_list).expect_err("int() of a list must be refused");
    assert!(err.contains("TypeError"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Program five: arithmetic, augmented assignment, fields, and fresh objects
// ---------------------------------------------------------------------------

/// Python's `//` and `%` floor; WebAssembly's `div_s` and `rem_s` truncate
/// toward zero. The two agree when the operands share a sign and differ by one
/// step when they do not, so every program with a negative operand got a
/// different number. The 0.15.0 arithmetic sweep checked division by zero and
/// never a negative operand.
#[test]
fn floor_division_and_modulo_follow_python() {
    let src = "def f(a: int, b: int) -> int:\n\
               \x20   return (a // b) * 1000 + (a % b)\n";
    // (a, b, CPython's a // b, CPython's a % b)
    for (a, b, q, r) in [
        (-7, 2, -4, 1),
        (7, -2, -4, -1),
        (-7, -2, 3, -1),
        (7, 2, 3, 1),
        (-7, 3, -3, 2),
        (7, -3, -3, -2),
        (-6, 3, -2, 0),
    ] {
        assert_eq!(
            harness::call_i32_2(src, "f", a, b),
            q * 1000 + r,
            "{a} // {b} and {a} % {b}"
        );
    }
}

/// `x op= v` is `x = x op v` and shares its codegen. It carried a separate
/// copy of the arithmetic, which was wrong in its own ways: string `+=` added a
/// length to an offset, `/=` divided as integers, float `%=` subtracted the
/// wrong way round. A list `+=` extends in place, as Python's does, so another
/// name for the same list sees it.
#[test]
fn augmented_assignment_matches_the_plain_form() {
    let src = "from typing import List\n\
               \n\
               def string_plus() -> int:\n\
               \x20   line = \"\"\n\
               \x20   for ch in \"abc\":\n\
               \x20       line += ch\n\
               \x20   line += \"!\"\n\
               \x20   return len(line)\n\
               \n\
               def float_div() -> float:\n\
               \x20   x = 7.0\n\
               \x20   x /= 2\n\
               \x20   return x\n\
               \n\
               def float_mod() -> float:\n\
               \x20   x = -7.5\n\
               \x20   x %= 2.0\n\
               \x20   return x\n\
               \n\
               def int_floor_mod() -> int:\n\
               \x20   x = -7\n\
               \x20   x %= 3\n\
               \x20   y = -7\n\
               \x20   y //= 2\n\
               \x20   return x * 10 + y\n\
               \n\
               def list_extends_in_place() -> int:\n\
               \x20   xs: List[int] = [1]\n\
               \x20   ys = xs\n\
               \x20   xs += [2, 3]\n\
               \x20   return len(ys)\n";
    assert_eq!(call_i32(src, "string_plus"), 4);
    assert_eq!(call_f64(src, "float_div"), 3.5);
    assert_eq!(call_f64(src, "float_mod"), 0.5);
    // -7 % 3 is 2 and -7 // 2 is -4.
    assert_eq!(call_i32(src, "int_floor_mod"), 16);
    assert_eq!(call_i32(src, "list_extends_in_place"), 3);

    // An int local cannot become a float mid-function, so `/=` on one is
    // refused rather than truncated back into its slot.
    let int_div = "def f() -> int:\n\
                   \x20   x = 7\n\
                   \x20   x /= 2\n\
                   \x20   return x\n";
    let err = try_compile(int_div).expect_err("'/=' on an int local must be refused");
    assert!(err.contains("makes 'x' a float"), "got: {err}");
}

/// The same for fields. The field version also held the object pointer in a
/// scratch local while the value was emitted, and did nothing at all for a
/// field the class does not have.
#[test]
fn augmented_assignment_to_a_field() {
    let src = "from typing import List\n\
               \n\
               class C:\n\
               \x20   def __init__(self):\n\
               \x20       self.n = -7\n\
               \x20       self.t = 0.5\n\
               \x20       self.s = \"\"\n\
               \x20       self.xs = [1]\n\
               \n\
               def modulo() -> int:\n\
               \x20   c = C()\n\
               \x20   c.n %= 3\n\
               \x20   return c.n\n\
               \n\
               def float_plus() -> float:\n\
               \x20   c = C()\n\
               \x20   c.t += 1\n\
               \x20   return c.t\n\
               \n\
               def string_plus() -> int:\n\
               \x20   c = C()\n\
               \x20   c.s += \"ab\"\n\
               \x20   c.s += \"c\"\n\
               \x20   return len(c.s)\n\
               \n\
               def list_in_place() -> int:\n\
               \x20   c = C()\n\
               \x20   ys = c.xs\n\
               \x20   c.xs += [2, 3]\n\
               \x20   return len(ys)\n\
               \n\
               def value_does_work() -> int:\n\
               \x20   c = C()\n\
               \x20   zs = [10, 20, 30]\n\
               \x20   c.n += zs[2]\n\
               \x20   return c.n\n";
    assert_eq!(call_i32(src, "modulo"), 2);
    assert_eq!(call_f64(src, "float_plus"), 1.5);
    assert_eq!(call_i32(src, "string_plus"), 3);
    assert_eq!(call_i32(src, "list_in_place"), 3);
    assert_eq!(call_i32(src, "value_does_work"), 23);

    let missing = "class C:\n\
                   \x20   def __init__(self):\n\
                   \x20       self.n = 0\n\
                   \n\
                   def f() -> int:\n\
                   \x20   c = C()\n\
                   \x20   c.nope += 1\n\
                   \x20   return 0\n";
    let err = try_compile(missing).expect_err("a missing field must be refused");
    assert!(err.contains("'C' has no attribute 'nope'"), "got: {err}");
}

/// A string field started from a literal (`self.s = ""`) was typed as nothing
/// in particular, so every read of it lost its length: `c.s = "abc";
/// len(c.s)` answered 6513249, the bytes "abc" read as an integer. Only fields
/// set from an annotated parameter came out right. A write to a field the
/// class never declares used to vanish; it is refused now.
#[test]
fn string_fields_keep_their_type_and_unknown_fields_are_refused() {
    let src = "class C:\n\
               \x20   def __init__(self):\n\
               \x20       self.s = \"\"\n\
               \x20   def add(self, t: str):\n\
               \x20       self.s = self.s + t\n\
               \n\
               def assigned() -> int:\n\
               \x20   c = C()\n\
               \x20   c.s = \"abc\"\n\
               \x20   return len(c.s)\n\
               \n\
               def grown_in_a_method() -> int:\n\
               \x20   c = C()\n\
               \x20   c.add(\"ab\")\n\
               \x20   c.add(\"c\")\n\
               \x20   return len(c.s)\n";
    assert_eq!(call_i32(src, "assigned"), 3);
    assert_eq!(call_i32(src, "grown_in_a_method"), 3);

    let undeclared = "class C:\n\
                      \x20   def __init__(self):\n\
                      \x20       self.n = 0\n\
                      \n\
                      def f() -> int:\n\
                      \x20   c = C()\n\
                      \x20   c.other = 1\n\
                      \x20   return c.n\n";
    let err = try_compile(undeclared).expect_err("a write to an undeclared field must be refused");
    assert!(err.contains("no attribute 'other' to assign"), "got: {err}");
}

/// Every evaluation of a literal is a new object. A literal built into one
/// compile-time region per site, so a function called twice returned the same
/// list both times, the second call reset the first result, a literal whose
/// element recursed into its own function had its earlier elements
/// overwritten, and a recursive loop over `range()` shared one range object
/// between activations.
#[test]
fn every_evaluation_of_a_literal_is_a_new_object() {
    let src = "from typing import List\n\
               \n\
               def make(n: int) -> List[int]:\n\
               \x20   xs: List[int] = []\n\
               \x20   xs.append(n)\n\
               \x20   return xs\n\
               \n\
               def pair() -> List[int]:\n\
               \x20   return [7, 8]\n\
               \n\
               def depth(n: int) -> int:\n\
               \x20   if n == 0:\n\
               \x20       return 0\n\
               \x20   return len(nest(n - 1))\n\
               \n\
               def nest(n: int) -> List[int]:\n\
               \x20   return [n, depth(n), n + 5]\n\
               \n\
               def walk(n: int) -> int:\n\
               \x20   total = 0\n\
               \x20   for i in range(n):\n\
               \x20       total += 1 + walk(i)\n\
               \x20   return total\n\
               \n\
               def two_calls() -> int:\n\
               \x20   a = make(1)\n\
               \x20   b = make(2)\n\
               \x20   b.append(3)\n\
               \x20   return len(a) * 10 + a[0]\n\
               \n\
               def two_literal_results() -> int:\n\
               \x20   p = pair()\n\
               \x20   q = pair()\n\
               \x20   q.append(9)\n\
               \x20   return len(p)\n\
               \n\
               def recursion_mid_build() -> int:\n\
               \x20   r = nest(2)\n\
               \x20   return r[0] * 100 + r[1] * 10 + r[2]\n\
               \n\
               def recursion_over_range() -> int:\n\
               \x20   return walk(4)\n";
    assert_eq!(call_i32(src, "two_calls"), 11);
    assert_eq!(call_i32(src, "two_literal_results"), 2);
    assert_eq!(call_i32(src, "recursion_mid_build"), 237);
    assert_eq!(call_i32(src, "recursion_over_range"), 15);

    // A dict literal's first pair used to be evaluated twice, once to learn its
    // types, so `{c.bump(): c.bump()}` bumped four times.
    let side_effects = "class C:\n\
                        \x20   def __init__(self):\n\
                        \x20       self.n = 0\n\
                        \x20   def bump(self) -> int:\n\
                        \x20       self.n += 1\n\
                        \x20       return self.n\n\
                        \n\
                        def f() -> int:\n\
                        \x20   c = C()\n\
                        \x20   d = {c.bump(): c.bump()}\n\
                        \x20   return c.n\n";
    assert_eq!(call_i32(side_effects, "f"), 2);
}

/// `for row in board` over a list of lists binds each row as a list, so
/// `sum(row)` walks it. The loop variable used to be typed only for string
/// elements, and `sum()` of an untyped value answered the value itself, which
/// here was the row's pointer. Anything `sum()` cannot walk is refused now.
#[test]
fn a_list_of_lists_binds_typed_rows_and_sum_refuses_what_it_cannot_walk() {
    let src = "from typing import List\n\
               \n\
               def population(board: List[List[int]]) -> int:\n\
               \x20   total = 0\n\
               \x20   for row in board:\n\
               \x20       total += sum(row)\n\
               \x20   return total\n\
               \n\
               def f() -> int:\n\
               \x20   return population([[1, 0, 1], [1, 1, 0]])\n";
    assert_eq!(call_i32(src, "f"), 4);

    let set_sum = "from typing import Set\n\
                   \n\
                   def f() -> int:\n\
                   \x20   s: Set[int] = {1, 2}\n\
                   \x20   return sum(s)\n";
    // A set is walked member by member now; CPython answers 3.
    assert_eq!(call_i32(set_sum, "f"), 3);
    let dict_sum = "from typing import Dict\n\
                    \n\
                    def f() -> int:\n\
                    \x20   d: Dict[int, int] = {1: 2, 5: 9}\n\
                    \x20   return sum(d)\n";
    // A dict walks its keys; CPython answers 6.
    assert_eq!(call_i32(dict_sum, "f"), 6);
}

/// A comprehension, `sum`, `sorted`, `min`, or `max` over a dict walked its
/// entries' slots as a list's, keys and values interleaved, so
/// `[k for k in {5: 3, 7: 2}]` was `[5, 3]` and a str key read as an int.
/// They walk its keys now, as CPython does.
#[test]
fn walking_a_dict_visits_its_keys() {
    let src = dedent(
        r#"
        def f() -> str:
            c = {"a": 3, "b": 2}
            d = {5: 3, 7: 2}
            return str([w for w in c]) + str([(w, c[w]) for w in c]) + str([k for k in d]) + str(sum(d)) + str(sorted(c)) + str(max(d))
        "#,
    );
    assert_eq!(
        call_str(&src, "f"),
        "['a', 'b'][('a', 3), ('b', 2)][5, 7]12['a', 'b']7"
    );
}

/// `a or b or c` is one operation over three operands in Python's AST, and only
/// two used to be accepted. It folds left, which keeps both the value and the
/// short-circuit order.
#[test]
fn boolean_chains_of_any_length() {
    let src = "def f(a: int, b: int, c: int) -> int:\n\
               \x20   if a or b or c:\n\
               \x20       x = 1\n\
               \x20   else:\n\
               \x20       x = 0\n\
               \x20   if a and b and c:\n\
               \x20       y = 1\n\
               \x20   else:\n\
               \x20       y = 0\n\
               \x20   return x * 10 + y\n";
    let three = |a, b, c| {
        harness::call_untyped_i32(
            src,
            "f",
            &[
                wasmi::Value::I32(a),
                wasmi::Value::I32(b),
                wasmi::Value::I32(c),
            ],
        )
    };
    assert_eq!(three(0, 0, 1), 10);
    assert_eq!(three(0, 0, 0), 0);
    assert_eq!(three(1, 1, 1), 11);
    assert_eq!(three(1, 1, 0), 10);
}

/// Operators that are TypeErrors in CPython pushed a 0 over their operands and
/// reported success.
#[test]
fn operators_cpython_rejects_are_refused() {
    let float_bits = "def f() -> float:\n\
                      \x20   a = 1.5\n\
                      \x20   return a | 2.0\n";
    let err = try_compile(float_bits).expect_err("'|' on a float must be refused");
    assert!(
        err.contains("unsupported operand type(s) for |"),
        "got: {err}"
    );

    let matmul = "def f() -> int:\n\
                  \x20   a = 2\n\
                  \x20   return a @ 3\n";
    let err = try_compile(matmul).expect_err("'@' on ints must be refused");
    assert!(err.contains("for @"), "got: {err}");
}

// ---------------------------------------------------------------------------
// Values compare by what they hold (collections, strings, dict keys)
// ---------------------------------------------------------------------------

/// Tuples and lists compare by value with `==`, `!=`, and the orderings, as
/// CPython's do: element by element, stopping at the first difference, with a
/// shorter sequence ordering first when one is a prefix of the other. Every
/// operator compared the two pointers, so `(a, 2) == (1, 2)` was False and
/// `(1, 2) < (1, 3)` answered by allocation order.
#[test]
fn tuples_and_lists_compare_by_value() {
    // (expression, CPython's answer)
    let cases: [(&str, i32); 16] = [
        ("(a, 2) == (1, 2)", 1),
        ("(a, 2) != (1, 3)", 1),
        ("(s, 1) == (\"x\", 1)", 1),
        ("(1.5, 2.0) == (1.5, 2.0)", 1),
        ("((1, 2), (3, 4)) == ((1, 2), (3, 4))", 1),
        ("[1, 2] == [1, 2]", 1),
        ("[1, 2] == [1, 2, 3]", 0),
        ("[s, \"r\"] == [\"x\", \"r\"]", 1),
        ("[1, 2] == (1, 2)", 0),
        ("(1, 2) < (1, 3)", 1),
        ("(2, 0) > (1, 9)", 1),
        ("(1, 2) <= (1, 2)", 1),
        ("(\"a\", 2) < (\"b\", 1)", 1),
        ("[1, 2] < [1, 2, 0]", 1),
        ("[3] > [2, 9]", 1),
        ("[1, 2] >= [1, 3]", 0),
    ];
    for (expr, expected) in cases {
        let src = format!(
            "def f() -> int:\n\
             \x20   a = 1\n\
             \x20   s = \"x\"\n\
             \x20   if {expr}:\n\
             \x20       return 1\n\
             \x20   return 0\n"
        );
        assert_eq!(call_i32(&src, "f"), expected, "{expr}");
    }
}

/// Strings order byte-wise, which for UTF-8 is code-point order, CPython's
/// order for `str`. Every ordering, and `is`, answered False whatever the
/// strings were.
#[test]
fn strings_order_and_compare_identity() {
    let cases: [(&str, i32); 6] = [
        ("a < b", 1),
        ("a > b", 0),
        ("a <= a", 1),
        ("b >= a", 1),
        ("\"ab\" < \"abc\"", 1),
        ("a is a", 1),
    ];
    for (expr, expected) in cases {
        let src = format!(
            "def f() -> int:\n\
             \x20   a = \"apple\"\n\
             \x20   b = \"banana\"\n\
             \x20   if {expr}:\n\
             \x20       return 1\n\
             \x20   return 0\n"
        );
        assert_eq!(call_i32(&src, "f"), expected, "{expr}");
    }
}

/// Everything built on `==` follows it: `in` over a list, `index`, `count`,
/// set membership and de-duplication, and dict keys. A set hashes a string by
/// its bytes and a tuple by its members, so equal values land in the same
/// bucket; a string used to hash by its offset, so one built at runtime missed
/// an equal member already in the set.
#[test]
fn containers_find_equal_values() {
    let src = "from typing import Dict, List, Set, Tuple\n\
               \n\
               def tuple_in_set() -> int:\n\
               \x20   s: Set[Tuple[int, int]] = {(1, 2)}\n\
               \x20   a = 1\n\
               \x20   return int((a, 2) in s)\n\
               \n\
               def tuple_set_dedup() -> int:\n\
               \x20   s: Set[Tuple[int, int]] = set()\n\
               \x20   s.add((1, 2))\n\
               \x20   s.add((1, 2))\n\
               \x20   s.add((2, 1))\n\
               \x20   return len(s)\n\
               \n\
               def tuple_in_list() -> int:\n\
               \x20   xs: List[Tuple[int, int]] = [(1, 2), (3, 4)]\n\
               \x20   return int((3, 4) in xs) * 100 + xs.index((3, 4)) * 10 + xs.count((1, 2))\n\
               \n\
               def tuple_dict_key() -> int:\n\
               \x20   d: Dict[Tuple[int, int], int] = {}\n\
               \x20   d[(1, 2)] = 5\n\
               \x20   d[(1, 2)] = 6\n\
               \x20   a = 1\n\
               \x20   return len(d) * 100 + d[(1, 2)] * 10 + d.get((a, 2), 0) // 6\n\
               \n\
               def runtime_string_in_set() -> int:\n\
               \x20   s: Set[str] = {\"ab\", \"cd\"}\n\
               \x20   x = \"a\" + \"b\"\n\
               \x20   t: Set[str] = set()\n\
               \x20   t.add(\"a\" + \"b\")\n\
               \x20   t.add(\"ab\")\n\
               \x20   return int(x in s) * 10 + len(t)\n";
    assert_eq!(call_i32(src, "tuple_in_set"), 1);
    assert_eq!(call_i32(src, "tuple_set_dedup"), 2);
    assert_eq!(call_i32(src, "tuple_in_list"), 111);
    assert_eq!(call_i32(src, "tuple_dict_key"), 161);
    assert_eq!(call_i32(src, "runtime_string_in_set"), 11);

    // A list cannot be a set member or a dict key: unhashable in CPython.
    let unhashable = "from typing import Dict, List\n\
                      \n\
                      def f() -> int:\n\
                      \x20   d: Dict[List[int], int] = {}\n\
                      \x20   d[[1]] = 2\n\
                      \x20   return len(d)\n";
    let err = try_compile(unhashable).expect_err("a list dict key must be refused");
    assert!(err.contains("unhashable type: 'list'"), "got: {err}");
}

/// A tuple subscript is an index whose value is a tuple. It was taken for a
/// slice, so `d[(1, 2)]` sliced the dict and answered its pointer, and
/// `xs[(1, 2)]` on a list returned `xs[1:2]`.
#[test]
fn a_tuple_subscript_is_an_index_not_a_slice() {
    let src = "from typing import Dict, Tuple\n\
               \n\
               def f() -> int:\n\
               \x20   d: Dict[Tuple[int, int], int] = {(1, 2): 5}\n\
               \x20   return d[(1, 2)] + d[1, 2]\n";
    assert_eq!(call_i32(src, "f"), 10);
}

/// `"b" in d.keys()` held the searched value in a scratch local while the
/// container was emitted, and the method call overwrote it.
#[test]
fn an_in_test_survives_a_container_that_does_work() {
    let src = "from typing import Dict, List\n\
               \n\
               def f() -> int:\n\
               \x20   d: Dict[str, int] = {\"a\": 1, \"b\": 2}\n\
               \x20   rows: List[List[int]] = [[1, 2], [3, 4]]\n\
               \x20   x = 3\n\
               \x20   return int(\"b\" in d.keys()) * 10 + int(x in rows[1])\n";
    assert_eq!(call_i32(src, "f"), 11);
}

// ---------------------------------------------------------------------------
// Tuple unpacking
// ---------------------------------------------------------------------------

/// Unpacked targets take their members' types. They were untyped, so a float
/// member bound as its low 32 bits, and a target could not be compared or
/// used as what it was. A value of the wrong length raises ValueError, which
/// it silently ignored before.
#[test]
fn unpacking_types_its_targets_and_checks_the_length() {
    let src = "from typing import List, Tuple\n\
               \n\
               def floats() -> float:\n\
               \x20   a, b = (1.5, 2.5)\n\
               \x20   return a + b\n\
               \n\
               def from_a_queue() -> int:\n\
               \x20   q: List[Tuple[int, int]] = [(1, 2)]\n\
               \x20   r, c = q.pop(0)\n\
               \x20   return int((r, c) == (1, 2))\n\
               \n\
               def too_many() -> int:\n\
               \x20   xs: List[int] = [1, 2, 3]\n\
               \x20   try:\n\
               \x20       x, y = xs\n\
               \x20       return 0\n\
               \x20   except ValueError:\n\
               \x20       return 1\n\
               \n\
               def too_few_around_a_star() -> int:\n\
               \x20   xs: List[int] = [1]\n\
               \x20   try:\n\
               \x20       a, *b, c = xs\n\
               \x20       return 0\n\
               \x20   except ValueError:\n\
               \x20       return 1\n";
    assert_eq!(call_f64(src, "floats"), 4.0);
    assert_eq!(call_i32(src, "from_a_queue"), 1);
    assert_eq!(call_i32(src, "too_many"), 1);
    assert_eq!(call_i32(src, "too_few_around_a_star"), 1);
}

// ---------------------------------------------------------------------------
// Module and class definitions are one object each
// ---------------------------------------------------------------------------

/// A module-level definition that is not a plain constant is evaluated once,
/// at instantiation, and every function shares it. Every read used to inline
/// the initializer, so each read was a new object: a mutation was lost the
/// moment it was made, an instance was new wherever it was named, and an
/// initializer ran once per mention.
#[test]
fn module_definitions_are_evaluated_once_and_shared() {
    let src = "from typing import Dict, List\n\
               \n\
               class Counter:\n\
               \x20   def __init__(self):\n\
               \x20       self.n = 0\n\
               \x20   def tick(self) -> int:\n\
               \x20       self.n += 1\n\
               \x20       return self.n\n\
               \n\
               G = [1]\n\
               D: Dict[int, int] = {}\n\
               C = Counter()\n\
               TRACK = Counter()\n\
               \n\
               def make() -> List[int]:\n\
               \x20   TRACK.tick()\n\
               \x20   return [1, 2, 3]\n\
               \n\
               DATA = make()\n\
               B = len(G)\n\
               \n\
               def grow(xs: List[int]):\n\
               \x20   xs.append(5)\n\
               \n\
               def mutated() -> int:\n\
               \x20   G.append(2)\n\
               \x20   grow(G)\n\
               \x20   G[0] = 9\n\
               \x20   return len(G) * 100 + G[0] * 10 + G[2]\n\
               \n\
               def dict_shared() -> int:\n\
               \x20   D[1] = 10\n\
               \x20   D[2] = 20\n\
               \x20   return len(D) * 100 + D[2]\n\
               \n\
               def instance_shared() -> int:\n\
               \x20   C.tick()\n\
               \x20   C.tick()\n\
               \x20   return C.tick()\n\
               \n\
               def initializer_ran_once() -> int:\n\
               \x20   return len(DATA) + len(DATA) + TRACK.n\n\
               \n\
               def evaluated_in_order() -> int:\n\
               \x20   return B\n";
    assert_eq!(call_i32(src, "mutated"), 395);
    assert_eq!(call_i32(src, "dict_shared"), 220);
    assert_eq!(call_i32(src, "instance_shared"), 3);
    assert_eq!(call_i32(src, "initializer_ran_once"), 7);
    // B = len(G) is taken at import, before `mutated()` could append.
    assert_eq!(call_i32(src, "evaluated_in_order"), 1);

    let forward = "B = len(A)\n\
                   A = [1, 2]\n\
                   \n\
                   def f() -> int:\n\
                   \x20   return B\n";
    let err = try_compile(forward).expect_err("a forward reference must be refused");
    assert!(
        err.contains("'A' is used before it is defined"),
        "got: {err}"
    );
}

/// A class-level variable is shared by the class the same way.
#[test]
fn class_variables_are_one_object() {
    let src = "class C:\n\
               \x20   items = []\n\
               \x20   LIMIT = 10\n\
               \x20   def add(self, v: int):\n\
               \x20       C.items.append(v)\n\
               \n\
               def f() -> int:\n\
               \x20   a = C()\n\
               \x20   b = C()\n\
               \x20   a.add(1)\n\
               \x20   b.add(2)\n\
               \x20   return len(C.items) * 100 + C.LIMIT\n";
    assert_eq!(call_i32(src, "f"), 210);
}

// ---------------------------------------------------------------------------
// Program six: annotated fields, augmented assignment through anything,
// round() and abs()
// ---------------------------------------------------------------------------

/// `self.items: Dict[str, Item] = {}` declares the field's type, which wins
/// over anything inferred from its values. It was refused ("Only variable
/// assignment supported"), which is how typed Python annotates a collection
/// field.
#[test]
fn annotated_fields_take_their_annotation() {
    let src = "from typing import Dict, List\n\
               \n\
               class Item:\n\
               \x20   def __init__(self, qty: int):\n\
               \x20       self.qty = qty\n\
               \n\
               class Store:\n\
               \x20   def __init__(self):\n\
               \x20       self.items: Dict[str, Item] = {}\n\
               \x20       self.log: List[str] = []\n\
               \x20   def put(self, sku: str, qty: int):\n\
               \x20       self.items[sku] = Item(qty)\n\
               \x20       self.log.append(sku)\n\
               \n\
               def f() -> int:\n\
               \x20   s = Store()\n\
               \x20   s.put(\"a\", 3)\n\
               \x20   s.put(\"b\", 4)\n\
               \x20   return s.items[\"b\"].qty * 100 + len(s.log) * 10 + len(s.log[1])\n";
    assert_eq!(call_i32(src, "f"), 421);
}

/// Augmented assignment through a subscript (`counts[w] += 1`) was refused
/// outright, and through a computed object (`self.items[k].qty += n`) it
/// would have evaluated the object twice. Each target is evaluated once now,
/// as in Python.
#[test]
fn augmented_assignment_through_subscripts_and_computed_objects() {
    let src = "from typing import Dict, List\n\
               \n\
               class It:\n\
               \x20   def __init__(self):\n\
               \x20       self.qty = 3\n\
               \n\
               def f() -> int:\n\
               \x20   c: Dict[str, int] = {\"a\": 1}\n\
               \x20   c[\"a\"] += 1\n\
               \x20   c[\"b\"] = 5\n\
               \x20   c[\"b\"] -= 2\n\
               \x20   xs: List[int] = [1, 2, 3]\n\
               \x20   i = 0\n\
               \x20   xs[i + 1] *= 10\n\
               \x20   d: Dict[str, It] = {\"k\": It()}\n\
               \x20   d[\"k\"].qty += 4\n\
               \x20   return c[\"a\"] * 1000 + c[\"b\"] * 100 + xs[1] + d[\"k\"].qty\n";
    assert_eq!(call_i32(src, "f"), 2327);

    // The object is evaluated once: a call in the target runs one time.
    let once = "class Box:\n\
                \x20   def __init__(self):\n\
                \x20       self.v = 0\n\
                \n\
                class Maker:\n\
                \x20   def __init__(self):\n\
                \x20       self.calls = 0\n\
                \x20       self.box = Box()\n\
                \x20   def get(self) -> Box:\n\
                \x20       self.calls += 1\n\
                \x20       return self.box\n\
                \n\
                def f() -> int:\n\
                \x20   m = Maker()\n\
                \x20   m.get().v += 5\n\
                \x20   return m.calls * 10 + m.box.v\n";
    assert_eq!(call_i32(once, "f"), 15);
}

/// `round()` rounds the exact binary value of a float, halves to even, as
/// CPython does. The shortcut `floor(x * 10**n + 0.5) / 10**n` disagrees
/// wherever the product is inexact, which is why 2.675 and 1.005 are here.
#[test]
fn round_matches_cpython_exactly() {
    // (x, ndigits, CPython's round(x, ndigits))
    let cases: [(&str, i32, f64); 14] = [
        ("2.675", 2, 2.67),
        ("1.005", 2, 1.0),
        ("0.125", 2, 0.12),
        ("0.375", 2, 0.38),
        ("2.5", 0, 2.0),
        ("3.5", 0, 4.0),
        ("-2.5", 0, -2.0),
        ("-0.4", 0, -0.0),
        ("99.99 * 0.95", 2, 94.99),
        ("1234.5678", 3, 1234.568),
        ("0.1 + 0.2", 1, 0.3),
        ("1e20", 2, 1e20),
        ("-7.25", 1, -7.2),
        ("123456789.123456789", 5, 123456789.12346),
    ];
    for (x, n, expected) in cases {
        let src = format!(
            "def f() -> float:\n\
             \x20   x = {x}\n\
             \x20   return round(x, {n})\n"
        );
        let got = call_f64(&src, "f");
        assert_eq!(
            got.to_bits(),
            expected.to_bits(),
            "round({x}, {n}) gave {got}"
        );
    }
    for (x, expected) in [
        ("2.5", 2),
        ("3.5", 4),
        ("-2.5", -2),
        ("2.6", 3),
        ("-0.4", 0),
    ] {
        let src = format!(
            "def f() -> int:\n\
             \x20   x = {x}\n\
             \x20   return round(x)\n"
        );
        assert_eq!(call_i32(&src, "f"), expected, "round({x})");
    }
    let abs_src = "def f() -> float:\n\
                   \x20   a = -7\n\
                   \x20   b = -2.5\n\
                   \x20   return abs(a) + abs(b)\n";
    assert_eq!(call_f64(abs_src, "f"), 9.5);
}

// ---------------------------------------------------------------------------
// Instances of sibling classes in one place (#128)
// ---------------------------------------------------------------------------

const SIBLING_SHAPES: &str = "from typing import Dict, List\n\
    \n\
    \n\
    class Shape:\n\
    \x20   def area(self) -> float:\n\
    \x20       return 0.0\n\
    \n\
    \n\
    class Circle(Shape):\n\
    \x20   def __init__(self, r: float):\n\
    \x20       self.r = r\n\
    \n\
    \x20   def area(self) -> float:\n\
    \x20       return 3.0 * self.r * self.r\n\
    \n\
    \n\
    class Rect(Shape):\n\
    \x20   def __init__(self, w: float, h: float):\n\
    \x20       self.w = w\n\
    \x20       self.h = h\n\
    \n\
    \x20   def area(self) -> float:\n\
    \x20       return self.w * self.h\n\
    \n\
    \n\
    class Holder:\n\
    \x20   def __init__(self):\n\
    \x20       self.shape = Circle(1.0)\n\
    \n\
    \x20   def swap(self) -> float:\n\
    \x20       self.shape = Rect(2.0, 3.0)\n\
    \x20       return self.shape.area()\n\
    \n\
    \n\
    def literal_loop() -> float:\n\
    \x20   shapes = [Circle(1.0), Rect(2.0, 3.0)]\n\
    \x20   total = 0.0\n\
    \x20   for s in shapes:\n\
    \x20       total += s.area()\n\
    \x20   return total\n\
    \n\
    \n\
    def literal_index() -> float:\n\
    \x20   shapes = [Rect(2.0, 3.0), Circle(1.0)]\n\
    \x20   return shapes[1].area()\n\
    \n\
    \n\
    def appended() -> float:\n\
    \x20   shapes = [Circle(1.0)]\n\
    \x20   shapes.append(Rect(2.0, 3.0))\n\
    \x20   return shapes[1].area()\n\
    \n\
    \n\
    def item_assigned() -> float:\n\
    \x20   shapes = [Circle(1.0), Circle(2.0)]\n\
    \x20   shapes[0] = Rect(2.0, 3.0)\n\
    \x20   return shapes[0].area()\n\
    \n\
    \n\
    def dict_values() -> float:\n\
    \x20   d = {\"c\": Circle(1.0), \"r\": Rect(2.0, 3.0)}\n\
    \x20   return d[\"r\"].area()\n\
    \n\
    \n\
    def reassigned_in_loop() -> float:\n\
    \x20   s = Circle(1.0)\n\
    \x20   total = 0.0\n\
    \x20   i = 0\n\
    \x20   while i < 2:\n\
    \x20       total += s.area()\n\
    \x20       s = Rect(2.0, 3.0)\n\
    \x20       i += 1\n\
    \x20   return total\n\
    \n\
    \n\
    def field_reassigned() -> float:\n\
    \x20   return Holder().swap()\n";

/// A list literal took its element class from its first element, and a local,
/// field, list element, or dict value kept the class of the first instance
/// stored in it. A method called through any of them was compiled as a direct
/// call to that class's method, so a `Rect` ran `Circle.area()` and read its
/// `w` as `r`. Each place now takes the nearest common base of everything
/// stored in it, so the call dispatches on the instance's own class.
#[test]
fn sibling_instances_dispatch_on_their_own_class() {
    for (func, expected) in [
        ("literal_loop", 9.0),
        ("literal_index", 3.0),
        ("appended", 6.0),
        ("item_assigned", 6.0),
        ("dict_values", 6.0),
        ("reassigned_in_loop", 9.0),
        ("field_reassigned", 6.0),
    ] {
        assert_eq!(call_f64(SIBLING_SHAPES, func), expected, "{func}()");
    }
}

/// An annotation the compiler trusts for dispatch and the program contradicts
/// (a `Rect` passed to a `Circle` parameter, or returned from `-> Circle`) has
/// no single class to dispatch from, so it is refused rather than running
/// `Circle`'s methods on a `Rect`. So is a method call on instances of classes
/// with no common base.
#[test]
fn an_instance_of_an_unrelated_class_is_refused() {
    let argument = format!(
        "{SIBLING_SHAPES}\n\
         def takes_circle(c: Circle) -> float:\n\
         \x20   return c.area()\n\
         \n\
         def f() -> float:\n\
         \x20   return takes_circle(Rect(2.0, 3.0))\n"
    );
    let err = try_compile(&argument).expect_err("a Rect passed as a Circle must be refused");
    assert!(
        err.contains("a Rect is used where a Circle is expected (argument 1 of takes_circle())")
            && err.contains("'Shape'"),
        "expected the classes, the argument, and the common base, got: {err}"
    );

    let returned = format!(
        "{SIBLING_SHAPES}\n\
         def make() -> Circle:\n\
         \x20   return Rect(2.0, 3.0)\n"
    );
    let err = try_compile(&returned).expect_err("a Rect returned as a Circle must be refused");
    assert!(
        err.contains("a Rect is used where a Circle is expected (a return value)"),
        "expected the return to be named, got: {err}"
    );

    let unrelated = format!(
        "{SIBLING_SHAPES}\n\
         def f() -> float:\n\
         \x20   xs = [Circle(1.0), Holder()]\n\
         \x20   return xs[0].area()\n"
    );
    assert!(
        try_compile(&unrelated).is_err(),
        "a method call on instances with no common base must be refused"
    );
    let measured = format!(
        "{SIBLING_SHAPES}\n\
         def f() -> int:\n\
         \x20   xs = [Circle(1.0), Holder()]\n\
         \x20   return len(xs)\n"
    );
    assert_eq!(call_i32(&measured, "f"), 2);
}

// ---------------------------------------------------------------------------
// Comprehensions over generators and iterators (#129)
// ---------------------------------------------------------------------------

const GENERATOR_COMPREHENSIONS: &str = "def evens(limit: int):\n\
    \x20   for i in range(limit):\n\
    \x20       if i % 2 == 0:\n\
    \x20           yield i\n\
    \n\
    \n\
    def halves(n: int):\n\
    \x20   i = 0\n\
    \x20   while i < n:\n\
    \x20       yield i / 2\n\
    \x20       i += 1\n\
    \n\
    \n\
    class Countdown:\n\
    \x20   def __init__(self, start: int):\n\
    \x20       self.n = start\n\
    \n\
    \x20   def __iter__(self) -> \"Countdown\":\n\
    \x20       return self\n\
    \n\
    \x20   def __next__(self) -> int:\n\
    \x20       if self.n <= 0:\n\
    \x20           raise StopIteration\n\
    \x20       self.n -= 1\n\
    \x20       return self.n + 1\n\
    \n\
    \n\
    def list_sum() -> int:\n\
    \x20   return sum([x for x in evens(10)])\n\
    \n\
    \n\
    def list_len() -> int:\n\
    \x20   return len([x for x in evens(10)])\n\
    \n\
    \n\
    def generator_expression() -> int:\n\
    \x20   return sum(x for x in evens(10))\n\
    \n\
    \n\
    def set_size() -> int:\n\
    \x20   return len({x % 4 for x in evens(10)})\n\
    \n\
    \n\
    def dict_size() -> int:\n\
    \x20   return len({x: x * x for x in evens(10)})\n\
    \n\
    \n\
    def filtered() -> int:\n\
    \x20   return len([x for x in evens(20) if x % 3 == 0])\n\
    \n\
    \n\
    def held_twice() -> int:\n\
    \x20   g = evens(6)\n\
    \x20   first = [x for x in g]\n\
    \x20   second = [x for x in g]\n\
    \x20   return len(first) * 10 + len(second)\n\
    \n\
    \n\
    def nested() -> int:\n\
    \x20   return sum([sum([y for y in evens(x)]) for x in [4, 6, 8]])\n\
    \n\
    \n\
    def user_iterator() -> int:\n\
    \x20   return sum([x * 10 for x in Countdown(4)])\n\
    \n\
    \n\
    def inside_try() -> int:\n\
    \x20   try:\n\
    \x20       return sum([x for x in evens(10)])\n\
    \x20   except ValueError:\n\
    \x20       return -1\n\
    \n\
    \n\
    def float_comprehension() -> float:\n\
    \x20   return sum([x for x in halves(5)])\n\
    \n\
    \n\
    def float_loop() -> float:\n\
    \x20   total = 0.0\n\
    \x20   for x in halves(5):\n\
    \x20       total += x\n\
    \x20   return total\n";

/// A comprehension sizes its result from its iterable before filling it, and
/// read a generator object as if it were a list: its first word became the
/// length and the words after it the elements, so `sum([x for x in evens(10)])`
/// answered 0. An iterator in a comprehension's first `for` is now drained into
/// a list first, for every comprehension kind, a generator held in a variable,
/// and a user class implementing `__iter__`/`__next__`.
#[test]
fn a_comprehension_drives_a_generator() {
    for (func, expected) in [
        ("list_sum", 20),
        ("list_len", 5),
        ("generator_expression", 20),
        ("set_size", 2),
        ("dict_size", 5),
        ("filtered", 4),
        ("held_twice", 30),
        ("nested", 20),
        ("user_iterator", 100),
        ("inside_try", 20),
    ] {
        assert_eq!(
            call_i32(GENERATOR_COMPREHENSIONS, func),
            expected,
            "{func}()"
        );
    }
}

/// `yield i / 2` was inferred as an int-yielding generator, since only float
/// literals, float parameters, and `float()` counted, so every value was
/// truncated, through a `for` loop and a comprehension alike.
#[test]
fn a_generator_of_true_division_yields_floats() {
    assert_eq!(call_f64(GENERATOR_COMPREHENSIONS, "float_loop"), 5.0);
    assert_eq!(
        call_f64(GENERATOR_COMPREHENSIONS, "float_comprehension"),
        5.0
    );
}

/// An inner `for` clause is evaluated once to size the result and again to
/// fill it, which would drain an iterator twice, so iterating one there is
/// refused with a hint.
#[test]
fn a_generator_in_an_inner_for_clause_is_refused() {
    let src = format!(
        "{GENERATOR_COMPREHENSIONS}\n\
         def f() -> int:\n\
         \x20   return sum([y for x in [1, 2] for y in evens(x * 4)])\n"
    );
    let err = try_compile(&src).expect_err("a generator in an inner for clause must be refused");
    assert!(
        err.contains("only the first 'for' of a comprehension"),
        "expected the inner clause to be named, got: {err}"
    );
}

// ---------------------------------------------------------------------------
// The board audit: constructs the board advertised that answered wrong
// ---------------------------------------------------------------------------

/// The refusal for `source`, asserting it names `needle`.
fn refused(source: &str, needle: &str) -> String {
    let err = try_compile(&dedent(source)).expect_err("this construct must be refused");
    assert!(err.contains(needle), "expected `{needle}` in: {err}");
    err
}

/// `str * int` and `int * str` answered "", and list and tuple repetition
/// trapped. Repetition copies the elements, so a nested list is shared by
/// every copy, as in CPython.
#[test]
fn sequence_repetition_and_concatenation() {
    let src = dedent(
        r#"
        def text() -> str:
            n = 3
            return "ab" * 3 + "|" + n * "c"

        def negative() -> int:
            return len("ab" * -2) + len([1] * -1)

        def zeros() -> int:
            xs = [0] * 5
            xs[3] = 7
            return len(xs) * 10 + xs[3]

        def reversed_operands() -> int:
            xs = 3 * [1, 2]
            return len(xs) * 10 + xs[5]

        def floats() -> float:
            xs = [1.5] * 3
            return xs[2] + len(xs)

        def tuples() -> int:
            t = (1, 2) * 3
            return len(t) * 10 + t[5]

        def shallow() -> int:
            grid = [[0]] * 3
            grid[0].append(1)
            return len(grid[2])

        def concatenated() -> int:
            xs = [1, 2] + [3]
            xs.append(4)
            words = ["a", "bb"] + ["ccc"]
            t = (1, "x") + (2.5,)
            return len(xs) * 1000 + xs[3] * 100 + len(words[2]) * 10 + len(t)

        def raw() -> int:
            return len(b"ab" * 4)
        "#,
    );
    assert_eq!(call_str(&src, "text"), "ababab|ccc");
    assert_eq!(call_i32(&src, "negative"), 0);
    assert_eq!(call_i32(&src, "zeros"), 57);
    assert_eq!(call_i32(&src, "reversed_operands"), 62);
    assert_eq!(call_f64(&src, "floats"), 4.5);
    assert_eq!(call_i32(&src, "tuples"), 62);
    assert_eq!(call_i32(&src, "shallow"), 2);
    assert_eq!(call_i32(&src, "concatenated"), 4433);
    assert_eq!(call_i32(&src, "raw"), 8);

    refused(
        "def f(n: int) -> int:\n    return len((1, 2) * n)\n",
        "repeat count must be a constant",
    );
}

/// `|` and `&` on two sets combined the two pointers as integers, `^` the
/// same, and `-` trapped. Each builds a new set now, for every element type.
#[test]
fn set_operators_methods_and_comparisons() {
    let src = dedent(
        r#"
        from typing import Set

        def ints() -> int:
            a = {1, 2, 3}
            b = {2, 3, 4}
            return len(a | b) * 1000 + len(a & b) * 100 + len(a ^ b) * 10 + len(a - b)

        def members() -> int:
            d = {1, 2, 3} - {2}
            r = len(d) * 10
            if 3 in d:
                r += 1
            if 2 in d:
                r += 100
            return r

        def strings() -> int:
            a = {"x", "y"}
            w = "x" + ""
            b: Set[str] = set()
            b.add(w)
            b.add("z")
            return len(a & b) * 10 + len(a | b)

        def floats() -> int:
            a = {1.5, 2.5}
            b = {2.5, 3.5}
            return len(a ^ b) * 10 + len(a | b)

        def grows() -> int:
            c = {1, 2} | {3}
            c.add(4)
            c.add(5)
            c.add(6)
            r = len(c)
            if 6 in c:
                r += 10
            return r

        def methods() -> int:
            a = {1, 2}
            return (
                len(a.union({2, 3, 4})) * 1000
                + len({1, 2, 3}.intersection({2, 3, 9})) * 100
                + len({1, 2, 3}.difference({2})) * 10
                + len({1, 2}.symmetric_difference({2, 3}))
            )

        def comparisons() -> int:
            a = {1, 2}
            b = {1, 2, 3}
            r = 0
            if a <= b:
                r += 1
            if a < b:
                r += 10
            if b > a:
                r += 100
            if a >= b:
                r += 1000
            if a == {2, 1}:
                r += 10000
            if a != b:
                r += 100000
            if b < b:
                r += 1000000
            return r

        def subset_methods() -> int:
            a = {"x", "y"}
            w = "x" + ""
            b = {w, "y", "z"}
            r = 0
            if a.issubset(b):
                r += 1
            if b.issuperset(a):
                r += 10
            if a.isdisjoint({"q"}):
                r += 100
            if a.isdisjoint(b):
                r += 1000
            return r
        "#,
    );
    assert_eq!(call_i32(&src, "ints"), 4221);
    assert_eq!(call_i32(&src, "members"), 21);
    assert_eq!(call_i32(&src, "strings"), 13);
    assert_eq!(call_i32(&src, "floats"), 23);
    assert_eq!(call_i32(&src, "grows"), 16);
    assert_eq!(call_i32(&src, "methods"), 4222);
    assert_eq!(call_i32(&src, "comparisons"), 110111);
    assert_eq!(call_i32(&src, "subset_methods"), 111);
}

/// `{1: 2} | {3: 4}` answered a dict of one entry. The merge keeps the left
/// dict's order, takes the right one's value for a shared key, and appends
/// the right one's new keys in its order.
#[test]
fn dict_union_merges_in_cpython_order() {
    let src = dedent(
        r#"
        def merged() -> int:
            d = {1: 2, 5: 6} | {3: 4, 5: 7}
            return len(d) * 100 + d[5] * 10 + d[3]

        def ordered() -> int:
            d = {"a": 1, "b": 2} | {"c": 3, "a": 9}
            t = 0
            for k in d:
                t = t * 10 + d[k]
            return t
        "#,
    );
    assert_eq!(call_i32(&src, "merged"), 374);
    assert_eq!(call_i32(&src, "ordered"), 923);
}

/// An operator applied to two values it is not defined for combined their
/// pointers as integers: `[1] | [2]`, `{1: 2} & {1: 2}`, two instances
/// added. CPython raises TypeError for each; here each is a compile error.
#[test]
fn operators_undefined_for_their_operands_are_refused() {
    for (source, needle) in [
        (
            "def f() -> int:\n    return len([1] - [1])\n",
            "for -: 'list' and 'list'",
        ),
        (
            "def f() -> int:\n    return len([1] | [2])\n",
            "for |: 'list' and 'list'",
        ),
        (
            "def f() -> int:\n    return len({1: 2} & {1: 2})\n",
            "for &: 'dict' and 'dict'",
        ),
        (
            "class P:\n    def __init__(self, v: int):\n        self.v = v\n\n\
             def f() -> int:\n    c = P(1) + P(2)\n    return 1\n",
            "for +: 'P' and 'P'",
        ),
        (
            "def f() -> int:\n    return len([1] + [2.5])\n",
            "different element types",
        ),
        (
            "def f() -> int:\n    return -\"a\"\n",
            "bad operand type for unary -: 'str'",
        ),
        (
            "def f() -> float:\n    return ~1.5\n",
            "bad operand type for unary ~: 'float'",
        ),
    ] {
        refused(source, needle);
    }
}

/// `tuple.index` pushed the position it found and branched past it, so it
/// answered -1 for every value the tuple held. Each position is compared at
/// its own width, and a missing value traps where CPython raises ValueError.
#[test]
fn tuple_index_and_count() {
    let src = dedent(
        r#"
        def found() -> int:
            return (4, 5, 6).index(6) * 10 + (4, 5, 4).index(4)

        def mixed() -> int:
            return (1, "x", True, "y").index("y")

        def floats() -> int:
            return (1.5, 2.5).index(2.5)

        def counted() -> int:
            w = "a" + "b"
            return (1, 2, 1, 1).count(1) * 10 + ("ab", "c", "ab").count(w)

        def repeated() -> int:
            return ((1, 2) * 3).count(2)

        def missing() -> int:
            return (1, 2).index(3)
        "#,
    );
    assert_eq!(call_i32(&src, "found"), 20);
    assert_eq!(call_i32(&src, "mixed"), 3);
    assert_eq!(call_i32(&src, "floats"), 1);
    assert_eq!(call_i32(&src, "counted"), 32);
    assert_eq!(call_i32(&src, "repeated"), 3);
    assert!(call_i32_traps(&src, "missing"));
    refused(
        "def f() -> int:\n    return (1, 2).frob(1)\n",
        "'frob' is not a method of tuple",
    );
}

/// Keyword arguments on a plain call were dropped: `f(1, b=5)` ran `f(1)`,
/// `C(1, y=7)` kept `y`'s default, and `enumerate(xs, start=10)` counted
/// from 0. They are placed by name now, and a builtin that does not take one
/// refuses it.
#[test]
fn keyword_arguments_reach_their_parameters() {
    let src = dedent(
        r#"
        def f(a: int, b: int = 1, c: int = 2) -> int:
            return a * 100 + b * 10 + c

        class C:
            def __init__(self, x: int, y: int = 3):
                self.x = x
                self.y = y

        def given() -> int:
            return f(1, b=5)

        def skipped() -> int:
            return f(1, c=7)

        def reordered() -> int:
            return f(c=1, a=2, b=3)

        def constructed() -> int:
            c = C(1, y=7)
            d = C(x=4)
            return c.y * 100 + d.x * 10 + d.y

        def enumerated() -> int:
            t = 0
            for i, x in enumerate([5, 6], start=10):
                t += i
            return t
        "#,
    );
    assert_eq!(call_i32(&src, "given"), 152);
    assert_eq!(call_i32(&src, "skipped"), 117);
    assert_eq!(call_i32(&src, "reordered"), 231);
    assert_eq!(call_i32(&src, "constructed"), 743);
    assert_eq!(call_i32(&src, "enumerated"), 21);

    refused(
        "def f() -> int:\n    return sum([1, 2], start=10)\n",
        "keyword argument 'start' is not supported in a call to 'sum()'",
    );
    refused(
        "def f(a: int, b: int) -> int:\n    return a\n\ndef g() -> int:\n    return f(1, c=2)\n",
        "unexpected keyword argument 'c'",
    );
    // Moving a computed keyword ahead of another would change the order the
    // two are evaluated in.
    refused(
        "def k() -> int:\n    return 1\n\ndef f(a: int, b: int) -> int:\n    return a\n\n\
         def g() -> int:\n    return f(b=k(), a=k())\n",
        "evaluated in a different order",
    );
}

/// `bool(x)` was erased to `x`, so `bool(2) + 1` was 3; `not 0.0` was False.
#[test]
fn bool_and_not_follow_truthiness() {
    let src = dedent(
        r#"
        def converted() -> int:
            return bool(2) + bool("") * 10 + bool([1]) * 100 + bool(0.0) * 1000

        def negated() -> int:
            r = 0
            if not 0.0:
                r += 1
            if not 2.5:
                r += 10
            return r
        "#,
    );
    assert_eq!(call_i32(&src, "converted"), 101);
    assert_eq!(call_i32(&src, "negated"), 1);
}

/// `len()` of a generator answered its first word, and a generator after
/// `zip()`'s first argument failed validation (#133). CPython raises
/// TypeError for the first; the second is refused until zip drives
/// iterators lazily. A generator first in zip() works.
#[test]
fn generators_have_no_len_and_lead_zip() {
    let src = dedent(
        r#"
        def evens(limit: int):
            for i in range(limit):
                if i % 2 == 0:
                    yield i

        def first() -> int:
            t = 0
            for a, b in zip(evens(10), [1, 2, 3, 4, 5]):
                t += a * b
            return t
        "#,
    );
    assert_eq!(call_i32(&src, "first"), 80);
    let gen = "def evens(limit: int):\n    for i in range(limit):\n        yield i\n\n";
    refused(
        &format!("{gen}def f() -> int:\n    return len(evens(3))\n"),
        "object of type 'generator' has no len()",
    );
    // A later argument is pulled one value per round, as zip pulls it.
    assert_eq!(
        call_i32(
            &format!(
                "{gen}def f() -> int:\n    t = 0\n    for a, b in zip([1, 2], evens(3)):\n        \
                 t += a * b\n    return t\n"
            ),
            "f"
        ),
        2
    );
}

/// A true division is a float wherever it is stored (#132): a field set from
/// one, a local, and a generator's lifted local were typed int, so the field
/// truncated 1.5 to 1.0 and the others failed validation.
#[test]
fn true_division_is_a_float_in_fields_locals_and_generators() {
    let src = dedent(
        r#"
        class Ratio:
            def __init__(self, a: int, b: int):
                self.v = a / b

        class Mean:
            def __init__(self):
                self.total = 7
                self.count = 2
                self.avg = self.total / self.count

        def ratio() -> float:
            return Ratio(3, 2).v

        def mean() -> float:
            return Mean().avg

        def local_div(a: int, b: int) -> float:
            x = a / b
            return x

        def local() -> float:
            return local_div(3, 2)

        def quarters(n: int):
            i = 0
            while i < n:
                x = i / 4
                yield x
                i += 1

        def total() -> float:
            t = 0.0
            for v in quarters(5):
                t += v
            return t
        "#,
    );
    assert_eq!(call_f64(&src, "ratio"), 1.5);
    assert_eq!(call_f64(&src, "mean"), 3.5);
    assert_eq!(call_f64(&src, "local"), 1.5);
    assert_eq!(call_f64(&src, "total"), 2.5);
    // Python never truncates a float on the way into an int-typed place.
    refused(
        "def f(a: int) -> int:\n    x = 1\n    x = a / 2\n    return x\n",
        "would truncate it",
    );
}

/// `min`/`max` compared floats as integers (failing validation), strings by
/// offset, and over a single iterable answered nothing at all. They keep the
/// first argument unless a later one is strictly smaller (larger), which is
/// what decides ties and NaN in CPython.
#[test]
fn min_and_max_follow_cpython() {
    let src = dedent(
        r#"
        def floats() -> float:
            return min(2.5, 1.5, 3.0) * 10 + max(2.5, 1.5, 3.0)

        def nan_first() -> bool:
            n = (1e308 * 10.0) - (1e308 * 10.0)
            x = min(n, 1.0)
            return x != x

        def nan_second() -> float:
            n = (1e308 * 10.0) - (1e308 * 10.0)
            return min(1.0, n)

        def strings() -> str:
            a = "b" + "c"
            return min(a, "ba", "bd") + max("ba", a, "bd")

        def ints() -> int:
            return min(3, 1, 2) * 10 + max(-1, -5)
        "#,
    );
    assert_eq!(call_f64(&src, "floats"), 18.0);
    assert_eq!(call_i32(&src, "nan_first"), 1);
    assert_eq!(call_f64(&src, "nan_second"), 1.0);
    assert_eq!(call_str(&src, "strings"), "babd");
    assert_eq!(call_i32(&src, "ints"), 9);
    assert_eq!(
        call_i32("def f() -> int:\n    return min([3, 1])\n", "f"),
        1
    );
    refused(
        "def f() -> float:\n    return max(1, 2.5)\n",
        "must all be ints",
    );
}

/// `isinstance(x, int)` answered False for every target that was not a user
/// class; the static type answers it. A value whose type is only known at run
/// time is refused rather than guessed.
#[test]
fn isinstance_against_builtin_types_and_tuples() {
    let src = dedent(
        r#"
        class A:
            pass

        class B(A):
            pass

        def builtins() -> int:
            r = 0
            if isinstance(3, int):
                r += 1
            if isinstance(True, int):
                r += 10
            if isinstance("a", (int, str)):
                r += 100
            if isinstance(1.5, int):
                r += 1000
            return r

        def classes() -> int:
            r = 0
            if isinstance(B(), A):
                r += 1
            if isinstance(A(), (B, int)):
                r += 10
            if issubclass(B, A):
                r += 100
            return r
        "#,
    );
    assert_eq!(call_i32(&src, "builtins"), 111);
    assert_eq!(call_i32(&src, "classes"), 101);
    refused(
        "def f(x) -> bool:\n    return isinstance(x, int)\n",
        "cannot be answered here",
    );
}

/// `except E as e` bound the exception's type code, not an object, so
/// `str(e)` answered "1" and `isinstance(e, E)` False; it binds the
/// exception object now. Re-raising, bare or by name, raises the caught
/// exception again rather than a generic one.
#[test]
fn except_as_names_only_re_raise_the_caught_exception() {
    assert_eq!(
        call_i32(
            "def f() -> int:\n    try:\n        raise ValueError(\"boom\")\n    \
             except ValueError as e:\n        return len(str(e))\n",
            "f"
        ),
        4
    );
    let src = dedent(
        r#"
        def bare() -> int:
            try:
                try:
                    raise ValueError("a")
                except ValueError:
                    raise
            except TypeError:
                return 1
            except ValueError:
                return 2
            return 0

        def named() -> int:
            try:
                try:
                    raise KeyError("a")
                except (ValueError, KeyError) as e:
                    raise e
            except KeyError:
                return 5
            return 0

        def nested() -> int:
            try:
                try:
                    raise ValueError("a")
                except ValueError:
                    try:
                        raise TypeError("b")
                    except TypeError:
                        pass
                    raise
            except ValueError:
                return 7
            except TypeError:
                return 8
            return 0
        "#,
    );
    assert_eq!(call_i32(&src, "bare"), 2);
    assert_eq!(call_i32(&src, "named"), 5);
    assert_eq!(call_i32(&src, "nested"), 7);
}

/// The `else` of a `try`, `while`, or `for` was dropped (the loop forms were
/// refused up front). Each runs exactly when CPython runs it now.
#[test]
fn else_clauses_of_try_and_loops() {
    let src = dedent(
        r#"
        def try_else() -> int:
            r = 0
            try:
                r = 1
            except ValueError:
                r = 2
            else:
                r = r + 10
            return r

        def try_else_raised() -> int:
            r = 0
            try:
                raise ValueError("x")
            except ValueError:
                r = 2
            else:
                r = 10
            return r

        def try_else_finally() -> int:
            r = 0
            try:
                r = 1
            except ValueError:
                r = 2
            else:
                r = r * 5
            finally:
                r = r + 100
            return r

        def while_else() -> int:
            i = 0
            r = 0
            while i < 3:
                i += 1
            else:
                r = 7
            return r + i

        def while_break() -> int:
            i = 0
            r = 0
            while i < 3:
                i += 1
                if i == 2:
                    break
            else:
                r = 7
            return r + i

        def for_else() -> int:
            r = 0
            for i in range(3):
                r += i
            else:
                r += 100
            return r

        def for_break() -> int:
            r = 0
            for i in [1, 2, 3]:
                if i == 2:
                    break
                r += i
            else:
                r += 100
            return r

        def nested_break() -> int:
            r = 0
            for j in range(3):
                for i in range(2):
                    if i == j:
                        break
                else:
                    r += 100
                r += 1
            return r

        def evens(n: int):
            for i in range(n):
                yield i

        def generator_else() -> int:
            r = 0
            for v in evens(3):
                r += v
            else:
                r += 50
            return r
        "#,
    );
    assert_eq!(call_i32(&src, "try_else"), 11);
    assert_eq!(call_i32(&src, "try_else_raised"), 2);
    assert_eq!(call_i32(&src, "try_else_finally"), 105);
    assert_eq!(call_i32(&src, "while_else"), 10);
    assert_eq!(call_i32(&src, "while_break"), 2);
    assert_eq!(call_i32(&src, "for_else"), 103);
    assert_eq!(call_i32(&src, "for_break"), 1);
    assert_eq!(call_i32(&src, "nested_break"), 103);
    assert_eq!(call_i32(&src, "generator_else"), 53);
}

/// Module-level and class-body statements other than definitions were
/// skipped, so a top-level loop or call silently never ran. At module level
/// they run now, where they stand (a chained assignment too); in a class body
/// they are still refused.
#[test]
fn statements_that_would_not_run_are_refused() {
    for (source, want) in [
        (
            "xs = []\nxs.append(1)\n\ndef f() -> int:\n    return len(xs)\n",
            1,
        ),
        (
            "n = 0\nfor i in range(3):\n    n += i\n\ndef f() -> int:\n    return n\n",
            3,
        ),
        ("n = 0\nn += 1\n\ndef f() -> int:\n    return n\n", 1),
        ("a = b = 2\n\ndef f() -> int:\n    return a + b\n", 4),
    ] {
        assert_eq!(call_i32(source, "f"), want, "{source}");
    }
    refused(
        "class C:\n    for i in range(2):\n        pass\n\ndef f() -> int:\n    return 1\n",
        "body of class 'C'",
    );
    // The `__main__` block runs only when the file is a script; a compiled
    // module is instantiated, as an import is.
    let guarded = "def f() -> int:\n    return 4\n\nif __name__ == \"__main__\":\n    f()\n";
    assert_eq!(call_i32(guarded, "f"), 4);
}

/// An unannotated parameter is one word, read back as an int, so a string
/// passed to one lost its length: `len(s)` answered 6513249 for "abc". Only
/// word-shaped values pass through an untyped place now.
#[test]
fn untyped_parameters_take_only_words() {
    // An unannotated parameter takes the type its calls pass, so a str or a
    // list reaches it whole, as in CPython.
    assert_eq!(
        call_i32(
            "def ln(s):\n    return len(s)\n\ndef f() -> int:\n    return ln(\"abc\")\n",
            "f"
        ),
        3
    );
    assert_eq!(
        call_i32(
            "def first(xs):\n    return xs[0]\n\ndef f() -> int:\n    return first([7, 8])\n",
            "f"
        ),
        7
    );
    let ints = "def add(a, b):\n    return a + b\n\ndef f() -> int:\n    return add(2, 3)\n";
    assert_eq!(call_i32(ints, "f"), 5);
}

/// `len(range(...))` read the range's start as a count; `len()` of a number
/// read memory at that address.
#[test]
fn len_of_a_range_and_of_a_number() {
    let src = dedent(
        r#"
        def ranges() -> int:
            r = range(5)
            return len(range(2, 10, 3)) * 1000 + len(r) * 100 + len(range(10, 2, -3)) * 10 + len(range(5, 1))
        "#,
    );
    assert_eq!(call_i32(&src, "ranges"), 3530);
    refused(
        "def f() -> int:\n    return len(5)\n",
        "object of type 'int' has no len()",
    );
}

/// The standard library's calls compiled to placeholders: `json.dumps`
/// answered "{}", `os.getcwd()` "/", `datetime.now()` the moment the module
/// was compiled, a runtime `re.match` a match whatever the input, and every
/// `logging` call nothing. A function the compiler does not implement is
/// refused, naming the call, and no release.
#[test]
fn standard_library_placeholders_are_refused() {
    for (source, needle) in [
        (
            "import os\n\ndef f() -> int:\n    return os.fork()\n",
            "'os.fork()'",
        ),
        (
            "import sys\n\ndef f() -> int:\n    return sys.getrefcount(1)\n",
            "'sys.getrefcount()'",
        ),
        (
            "import random\n\ndef f() -> float:\n    return random.betavariate(1.0, 2.0)\n",
            "'random.betavariate()'",
        ),
        (
            "import math\n\ndef f() -> float:\n    return math.erf(0.5)\n",
            "'math.erf()'",
        ),
    ] {
        let err = refused(source, needle);
        assert!(
            !err.contains("0.20.0"),
            "a refusal names no release that will not exist: {err}"
        );
    }
}

/// `re.sub` and `re.escape` over constants give CPython's string: folded
/// where the `regex` crate and CPython provably agree (the fold used the
/// crate's replacement syntax and resumed differently after an empty match),
/// matched at run time otherwise.
#[test]
fn regex_folds_match_cpython_or_refuse() {
    let src = dedent(
        r#"
        import re

        def removed() -> str:
            return re.sub(r"\d", "", "a1b2c3")

        def groups() -> str:
            return re.sub(r"(\w+)@(\w+)", r"\2 at \1", "me@host")

        def flagged() -> str:
            return re.sub("A", "-", "aA", flags=re.I)

        def counted() -> str:
            return re.sub(r"\d+", "X", "a1b2c3", count=2)

        def empty_matches() -> str:
            return re.sub("x*", "-", "abxd")

        def backreference() -> str:
            return re.sub(r"(a)\1", "", "aa")

        def dollar() -> str:
            return re.sub("a", "$x", "aa")

        def escaped() -> str:
            return re.escape("a b.c")
        "#,
    );
    assert_eq!(call_str(&src, "removed"), "abc");
    assert_eq!(call_str(&src, "groups"), "host at me");
    assert_eq!(call_str(&src, "flagged"), "--");
    assert_eq!(call_str(&src, "counted"), "aXbXc3");
    assert_eq!(call_str(&src, "dollar"), "$x$x");
    assert_eq!(call_str(&src, "escaped"), "a\\ b\\.c");
    assert_eq!(call_str(&src, "empty_matches"), "-a-b--d-");
    assert_eq!(call_str(&src, "backreference"), "");
}

/// The standard library's string constants were never interned, so `os.sep`
/// read the bytes at offset 0; `os.name` was "wasm", which no CPython
/// reports.
#[test]
fn standard_library_string_constants() {
    let src = dedent(
        r#"
        import os

        def joined() -> str:
            return os.name + os.sep + os.pathsep + os.curdir + os.pardir + os.extsep
        "#,
    );
    assert_eq!(call_str(&src, "joined"), "posix/:....");
}

/// Constant `%` formatting rendered `%5d`, `%.2f`, and `%r` as written, `%x`
/// in decimal, `%d` of a float with its fraction, and `%s` of True as
/// "true". A runtime operand failed validation; it formats now.
#[test]
fn constant_percent_formatting_matches_cpython() {
    let src = dedent(
        r#"
        def widths() -> str:
            return "%5d|%.2f|%x|%r" % (42, 3.14159, 255, "a")

        def flags() -> str:
            return "%+05d|%-6.2f|%#x|%o|%X" % (42, -1.005, 255, 8, 3054)

        def conversions() -> str:
            return "%d %s %r %%" % (3.7, True, "it's")

        def strings() -> str:
            return "%.1s|%5s|%-5s|" % ("abc", "ab", "cd")
        "#,
    );
    assert_eq!(call_str(&src, "widths"), "   42|3.14|ff|'a'");
    assert_eq!(call_str(&src, "flags"), "+0042|-1.00 |0xff|10|BEE");
    assert_eq!(call_str(&src, "conversions"), "3 True \"it's\" %");
    assert_eq!(call_str(&src, "strings"), "a|   ab|cd   |");
    assert_eq!(
        call_str_1("def f(n: int) -> str:\n    return \"%d!\" % n\n", "f", 7),
        "7!"
    );
    refused(
        "def f() -> str:\n    return \"%d %d\" % (1,)\n",
        "not enough arguments",
    );
    refused(
        "def f() -> str:\n    return \"%d\" % (1, 2)\n",
        "not all arguments converted",
    );
    refused(
        "def f() -> str:\n    return \"%q\" % 1\n",
        "unsupported format character 'q'",
    );
    refused(
        "def f() -> str:\n    return \"%x\" % 1.5\n",
        "an integer is required",
    );
}

/// Decorators CPython does not define (`@memoize`, `@timer`, ...) compiled as
/// no-ops where CPython raises NameError.
#[test]
fn decorators_cpython_does_not_define_are_refused() {
    for name in [
        "memoize",
        "debug",
        "timer",
        "default_value",
        "type_check",
        "pure",
        "wasm_export",
    ] {
        refused(
            &format!("@{name}\ndef f() -> int:\n    return 1\n"),
            &format!("decorator '@{name}'"),
        );
    }
}

/// `print()` wrote nothing: a module had no output channel. It writes to
/// standard output through WASI's `fd_write`, the one import a program that
/// prints makes; a program that does not print imports nothing.
#[test]
fn print_writes_to_stdout_through_wasi() {
    let src = "def f() -> int:\n    print(\"hello\", 1, 2.5, [1, 2], sep=\"|\")\n    return 3\n";
    let wasm = try_compile(src).expect("print compiles");
    let module = wasmi::Module::new(&wasmi::Engine::default(), &wasm[..]).expect("valid module");
    let imports: Vec<String> = module
        .imports()
        .map(|i| format!("{}.{}", i.module(), i.name()))
        .collect();
    assert_eq!(imports, ["wasi_snapshot_preview1.fd_write"]);
    assert_eq!(
        harness::call_i32_printing(src, "f"),
        (3, "hello|1|2.5|[1, 2]\n".to_string())
    );
    let quiet = try_compile("def f() -> int:\n    return 3\n").expect("compiles");
    let module = wasmi::Module::new(&wasmi::Engine::default(), &quiet[..]).expect("valid module");
    assert_eq!(
        module.imports().count(),
        0,
        "a program that prints nothing imports nothing"
    );
}

/// A module's top level runs in source order: every class variable used to
/// be evaluated before every module variable, so `A = mark("first")` ahead of
/// `class C: y = mark("second")` printed second, then first.
#[test]
fn class_variables_run_at_their_class_statement() {
    let run = run_main(
        &dedent(
            r#"
            def mark(s: str) -> int:
                print(s)
                return 1

            A = mark("first")

            class C:
                y = mark("second")

            B = mark("third")

            if __name__ == "__main__":
                print(A + C.y + B)
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stdout, "first\nsecond\nthird\n3\n");
}

/// A standard-library module's name read where no import binds it compiled
/// as if imported: `math.floor(2.5)` with no `import math` answered 2, and so
/// did a function reading a module another function imported. CPython raises
/// NameError for both.
#[test]
fn an_unimported_module_name_is_refused() {
    refused(
        "def f() -> int:\n    return math.floor(2.5)\n",
        "name 'math' is not defined here: CPython raises NameError",
    );
    refused(
        "def f() -> int:\n    import math\n    return 1\n\ndef g() -> int:\n    return math.floor(2.5)\n",
        "name 'math' is not defined here: CPython raises NameError",
    );
}

/// Placeholders the audit found in calls the board did not list: `super()`
/// with no base method answered 0, `namedtuple()` a null pointer, and the
/// statement form of a dynamic import stored the module's name. A constant
/// name is now the import it names; a computed one is still refused.
#[test]
fn remaining_placeholders_are_refused() {
    refused(
        "class A:\n    def m(self) -> int:\n        return super().m()\n\ndef f() -> int:\n    return A().m()\n",
        "'super' object has no attribute 'm'",
    );
    refused(
        "from collections import namedtuple\n\ndef f() -> int:\n    P = namedtuple(\"P\", \"x y\")\n    return 1\n",
        "namedtuple() is supported as a module-level assignment",
    );
    refused(
        "def f(name: str) -> int:\n    __import__(name)\n    return 1\n",
        "computed at run time",
    );
}

// ---------------------------------------------------------------------------
// Found by the board tests: a test per feature turned up these
// ---------------------------------------------------------------------------

/// `is` and `is not` dropped both operands and answered False, so `x is None`
/// was never true and `while node is not None` never ran. Identity is the
/// word now; where None and 0 share it (an `Optional[int]`, an untyped
/// value) the test is refused rather than guessed.
#[test]
fn identity_and_is_none() {
    let src = dedent(
        r#"
        from typing import Optional

        class Node:
            def __init__(self, v: int):
                self.v = v
                self.next: Optional["Node"] = None

        def walk() -> int:
            a = Node(1)
            a.next = Node(2)
            n = 0
            cur = a
            while cur is not None:
                n += cur.v
                cur = cur.next
            return n

        def label(x: Optional[str]) -> str:
            if x is None:
                return "none"
            return x

        def labels() -> str:
            return label(None) + label("a")

        def instances() -> int:
            a = Node(1)
            b = Node(1)
            c = a
            r = 0
            if a is not b:
                r += 1
            if a is c:
                r += 10
            return r
        "#,
    );
    assert_eq!(call_i32(&src, "walk"), 3);
    assert_eq!(call_str(&src, "labels"), "nonea");
    assert_eq!(call_i32(&src, "instances"), 11);
    // An optional int is boxed, so None is told apart from 0; past the None
    // test its number is returned as an int.
    let narrowed = "from typing import Optional\n\ndef f(x: Optional[int]) -> int:\n    if x is None:\n        \
                    return -1\n    return x\n\ndef g() -> int:\n    return f(None) * 100 + f(0) * 10 + f(7)\n";
    assert_eq!(call_i32(narrowed, "g"), -93);
    refused(
        "def f(x) -> int:\n    return 1 if x is None else 2\n",
        "cannot tell None from 0",
    );
}

/// A generator's tuple-unpacking targets stayed WASM locals of its step
/// function, so `a, b = b, a + b` restarted from zero on every resume and
/// the first ten Fibonacci numbers summed to 0. A loop target read after a
/// `yield` would lose its value the same way, and is refused.
#[test]
fn generator_unpacking_survives_yield() {
    let src = dedent(
        r#"
        def fib():
            a, b = 0, 1
            while True:
                yield a
                a, b = b, a + b

        def total() -> int:
            t = 0
            g = fib()
            for i in range(10):
                t += next(g)
            return t

        def pairs():
            for k, v in {"a": 1, "bb": 2}.items():
                yield len(k) * v

        def weighted() -> int:
            t = 0
            for x in pairs():
                t += x
            return t
        "#,
    );
    assert_eq!(call_i32(&src, "total"), 88);
    assert_eq!(call_i32(&src, "weighted"), 5);
    // A loop target read after a `yield` keeps the loop's last value.
    assert_eq!(
        call_i32(
            "def lost():\n    for i in range(3):\n        pass\n    yield 1\n    yield i\n\n\
             def f() -> int:\n    t = 0\n    for x in lost():\n        t += x\n    return t\n",
            "f"
        ),
        3
    );
}

/// The key and value loops over a dict read every key and value as an int
/// word, so a string key had no length and a float value was half a float.
#[test]
fn dict_loops_bind_keys_and_values_at_their_types() {
    let src = dedent(
        r#"
        def keys() -> int:
            d = {"a": 1, "bb": 2}
            t = 0
            for k in d.keys():
                t += len(k)
            for k, v in d.items():
                t += len(k) * v * 100
            return t

        def floats() -> float:
            d = {"x": 1.5, "y": 2.25}
            t = 0.0
            for v in d.values():
                t += v
            for k, v in d.items():
                t += v
            return t

        def strings() -> str:
            d = {1: "p", 2: "qq"}
            out = ""
            for v in d.values():
                out = out + v
            return out
        "#,
    );
    assert_eq!(call_i32(&src, "keys"), 503);
    assert_eq!(call_f64(&src, "floats"), 7.5);
    assert_eq!(call_str(&src, "strings"), "pqq");
}

/// `from math import pi, e` read both names as undefined, which pushed -999
/// each: `pi + e` answered -1998. A from-import reads through the module now,
/// and a name nothing binds is a compile error.
#[test]
fn from_imported_constants_and_undefined_names() {
    let src = "from math import pi, e\n\ndef f() -> float:\n    return pi + e\n";
    assert_eq!(
        call_f64(src, "f"),
        std::f64::consts::PI + std::f64::consts::E
    );
    refused(
        "from logging import setLoggerClass\n\ndef f() -> int:\n    setLoggerClass(5)\n    return 1\n",
        "'logging.setLoggerClass()'",
    );
    refused(
        "def f() -> int:\n    return missing + 1\n",
        "name 'missing' is not defined",
    );
}

/// A str or bytes slice ignored its step, so `s[::-1]` answered `s`.
#[test]
fn stepped_text_slices() {
    let src = dedent(
        r#"
        def w() -> str:
            return "abcdefg" + ""

        def slices() -> str:
            s = w()
            return s[::-1] + "|" + s[1::2] + "|" + s[4:1:-1] + "|" + s[-1:-4:-1] + "|" + s[10::-3] + "|" + s[1:4:-1]

        def raw() -> int:
            b = b"abcdef"
            return len(b[::-2]) * 1000 + b[::-2][0]
        "#,
    );
    assert_eq!(call_str(&src, "slices"), "gfedcba|bdf|edc|gfe|gda|");
    assert_eq!(call_i32(&src, "raw"), 3102);
}

/// `center()` put an odd margin's extra space on the right always, where
/// CPython puts it on the left for an odd width; and a fill character was
/// ignored on a literal receiver and refused on a runtime one.
#[test]
fn layout_margins_and_fill_characters() {
    let src = dedent(
        r#"
        def w(s: str) -> str:
            return s + ""

        def runtime() -> str:
            return w("ab").center(5) + "|" + w("abc").center(6, "*") + "|" + w("a").ljust(3, ".") + "|" + w("a").rjust(3, "-")

        def literal() -> str:
            return "ab".center(5) + "|" + "abc".center(6, "*") + "|" + "a".ljust(3, ".") + "|" + "a".rjust(3, "-")
        "#,
    );
    let expected = "  ab |*abc**|a..|--a";
    assert_eq!(call_str(&src, "runtime"), expected);
    assert_eq!(call_str(&src, "literal"), expected);
}

/// A function declared `-> None` returned a word its call statement did not
/// drop, so calling one inside a loop failed validation; where its value is
/// used, the value is None.
#[test]
fn none_returning_calls_in_loops_and_as_values() {
    let src = dedent(
        r#"
        class Q:
            def __init__(self):
                self.n = 0

            def push(self, v: int) -> None:
                self.n += v

        def nothing() -> None:
            pass

        def f() -> int:
            q = Q()
            for i in range(4):
                q.push(i)
            r = q.n
            if nothing() is None:
                r += 100
            return r
        "#,
    );
    assert_eq!(call_i32(&src, "f"), 106);
}

/// `"{} {0}".format(n)` mixed automatic and numbered fields, which CPython
/// rejects with ValueError, and compiled.
#[test]
fn format_refuses_mixed_field_numbering() {
    refused(
        "def f(n: int) -> str:\n    return \"{} {0}\".format(n)\n",
        "cannot switch from automatic field numbering",
    );
}

/// `list.remove(v)` of a value the list does not hold did nothing, where
/// CPython raises ValueError: a handler never ran and the list kept its length.
#[test]
fn list_remove_of_missing_value_raises() {
    let src = dedent(
        r#"
        from typing import List

        def drop(xs: List[int], v: int) -> int:
            xs.remove(v)
            return len(xs)

        def f() -> int:
            xs = [1, 2, 3]
            r = 0
            try:
                xs.remove(9)
            except ValueError:
                r += 1
            try:
                drop(xs, 9)
            except ValueError:
                r += 10
            xs.remove(2)
            r += 100 * len(xs)
            for v in [1, 5]:
                try:
                    xs.remove(v)
                    r += 1000
                except ValueError:
                    r += 10000
            return r

        def g() -> int:
            words = ["a", "b", "a"]
            words.remove("a")
            try:
                words.remove("c")
            except ValueError:
                return len(words) * 10 + len(words[0])
            return 0

        def h() -> int:
            xs = [1]
            xs.remove(5)
            return len(xs)
        "#,
    );
    assert_eq!(call_i32(&src, "f"), 11211);
    assert_eq!(call_i32(&src, "g"), 21);
    assert!(call_i32_traps(&src, "h"));
}

/// An exception raised inside an expression that opens its own block (a
/// comprehension's loop or filter, the right operand of `and`/`or`, an arm of
/// a conditional expression) reaches the enclosing `try`. The branch out of
/// the expression was counted from the statement's depth, one frame short per
/// block: a comprehension raising inside a `try` looped forever, and `and`
/// failed validation.
#[test]
fn raise_inside_a_nested_expression_reaches_the_try() {
    let src = dedent(
        r#"
        from typing import Dict, List

        def boom(x: int) -> int:
            if x > 2:
                raise ValueError()
            return x

        def comprehension() -> int:
            try:
                ys = [boom(i) for i in range(5)]
                return 1
            except ValueError:
                return 2

        def nested_comprehension() -> int:
            try:
                ys = [[boom(i + j) for j in range(3)] for i in range(3)]
                return 1
            except ValueError:
                return 3

        def comprehension_filter() -> int:
            try:
                ys = [i for i in range(5) if boom(i) > 0]
                return 1
            except ValueError:
                return 4

        def missing_key() -> int:
            d: Dict[int, int] = {1: 1}
            try:
                ys = [d[i] for i in range(3)]
                return 1
            except KeyError:
                return 5

        def right_of_or() -> int:
            try:
                ok = False or boom(9) > 0
                return 1
            except ValueError:
                return 6

        def conditional_arm() -> int:
            xs: List[int] = [1]
            try:
                v = xs[5] if len(xs) > 0 else 0
                return v
            except IndexError:
                return 7
        "#,
    );
    assert_eq!(call_i32(&src, "comprehension"), 2);
    assert_eq!(call_i32(&src, "nested_comprehension"), 3);
    assert_eq!(call_i32(&src, "comprehension_filter"), 4);
    assert_eq!(call_i32(&src, "missing_key"), 5);
    assert_eq!(call_i32(&src, "right_of_or"), 6);
    assert_eq!(call_i32(&src, "conditional_arm"), 7);
}

/// A list method's argument is emitted before the list pointer is parked in a
/// scratch local, since emitting the argument can use the same locals. With
/// the pointer parked first, `xs.index(ys.index(1))` searched `ys` and
/// `xs.pop(ys.pop())` popped `ys` twice, both reported as success; and a tuple
/// passed to `extend` was dropped, so the list stayed as it was.
#[test]
fn list_method_arguments_do_not_clobber_the_list() {
    let src = dedent(
        r#"
        from typing import List

        def index_nested() -> int:
            xs: List[int] = [10, 20, 30, 1]
            ys: List[int] = [5, 1, 7]
            return xs.index(ys.index(1))

        def pop_nested() -> int:
            xs: List[int] = [10, 20, 30, 40]
            ys: List[int] = [0, 1, 2]
            v = xs.pop(ys.pop())
            return v * 100 + len(xs) * 10 + len(ys)

        def pop_index_arg() -> int:
            xs: List[int] = [10, 20, 30, 40]
            ys: List[int] = [5, 6, 7]
            v = xs.pop(ys.index(7))
            return v + len(xs)

        def count_nested() -> int:
            xs: List[int] = [1, 1, 2, 1]
            ys: List[int] = [5, 1]
            return xs.count(ys.index(1))

        def extend_nested() -> int:
            xs: List[int] = [1, 2]
            ys: List[int] = [7, 8, 9]
            xs.extend([ys.index(8), ys.pop()])
            return xs[2] * 10 + xs[3] + len(xs) * 100

        def extend_tuple() -> int:
            xs: List[int] = [1]
            xs.extend((2, 3))
            return len(xs) * 10 + xs[2]
        "#,
    );
    assert_eq!(call_i32(&src, "index_nested"), 3);
    assert_eq!(call_i32(&src, "pop_nested"), 3032);
    assert_eq!(call_i32(&src, "pop_index_arg"), 33);
    assert_eq!(call_i32(&src, "count_nested"), 3);
    assert_eq!(call_i32(&src, "extend_nested"), 419);
    assert_eq!(call_i32(&src, "extend_tuple"), 33);
}

/// `list.index`, `set.remove`, and `list.pop` raise where CPython does, so a
/// handler runs, including across a call; they trapped.
#[test]
fn collection_faults_raise() {
    let src = dedent(
        r#"
        from typing import List, Set

        def take(xs: List[int]) -> int:
            return xs.pop()

        def index_missing() -> int:
            xs: List[int] = [1, 2]
            try:
                return xs.index(9)
            except ValueError:
                return 7

        def set_remove_missing() -> int:
            s: Set[int] = {1, 2}
            try:
                s.remove(9)
                return 0
            except KeyError:
                return len(s) * 10 + 1

        def pop_out_of_range() -> int:
            xs: List[int] = [1, 2, 3]
            r = 0
            try:
                xs.pop(5)
            except IndexError:
                r += 1
            try:
                xs.pop(-4)
            except IndexError:
                r += 10
            r += xs.pop(-1) * 100
            return r + len(xs) * 1000

        def through_a_call() -> int:
            xs: List[int] = [4]
            total = take(xs)
            try:
                total += take(xs)
            except IndexError:
                total += 50
            return total

        def uncaught() -> int:
            xs: List[int] = []
            return xs.pop()
        "#,
    );
    assert_eq!(call_i32(&src, "index_missing"), 7);
    assert_eq!(call_i32(&src, "set_remove_missing"), 21);
    assert_eq!(call_i32(&src, "pop_out_of_range"), 2311);
    assert_eq!(call_i32(&src, "through_a_call"), 54);
    assert!(call_i32_traps(&src, "uncaught"));
}

/// `dict.get` keeps the dict and the key in held slots while the default is
/// emitted, and reads a float or str value at its own width. The pointer sat in
/// a scratch local, so `d.get(xs.index(2), -1)` searched with a clobbered
/// pointer and answered the default; a float value failed validation.
#[test]
fn dict_get_keeps_its_operands_and_width() {
    let src = dedent(
        r#"
        from typing import Dict, List

        def nested_key() -> int:
            d: Dict[int, int] = {1: 100, 2: 200}
            xs: List[int] = [5, 2]
            return d.get(xs.index(2), -1)

        def nested_default() -> int:
            d: Dict[str, int] = {"a": 1, "b": 2}
            return d.get("q", d.get("b", 0)) * 10 + d.get("a", 9)

        def float_value() -> float:
            d: Dict[str, float] = {"a": 1.5}
            return d.get("b", 2.0) + d.get("a", 0.0)

        def str_value() -> int:
            d: Dict[str, str] = {"a": "hello"}
            return len(d.get("a", "x")) * 10 + len(d.get("b", "xyz"))
        "#,
    );
    assert_eq!(call_i32(&src, "nested_key"), 100);
    assert_eq!(call_i32(&src, "nested_default"), 21);
    assert_eq!(call_f64(&src, "float_value"), 3.5);
    assert_eq!(call_i32(&src, "str_value"), 53);
}

// ---------------------------------------------------------------------------
// Values of the wrong type in a typed place
// ---------------------------------------------------------------------------

/// A collection whose elements are of another type than the slot's is
/// refused. A `List[str]` passed as a `List[int]` answered with the string's
/// offset plus one (5), a `str` appended to a `List[int]` the same, and a
/// `str` stored as a `Dict[str, int]` value 18; CPython raises TypeError at
/// each `+ 1`.
#[test]
fn collections_of_the_wrong_element_type_are_refused() {
    let cases = [
        (
            "from typing import List\n\ndef g(xs: List[int]) -> int:\n    return xs[0] + 1\n\ndef f() -> int:\n    return g([\"ab\"])\n",
            "its elements are read back as 'int' and they are 'str'",
        ),
        (
            "from typing import List\n\ndef f() -> int:\n    xs: List[int] = []\n    xs.append(\"ab\")\n    return xs[0] + 1\n",
            "stores a 'str' into a collection whose elements are 'int'",
        ),
        (
            "from typing import Dict\n\ndef f() -> int:\n    d: Dict[str, int] = {}\n    d[\"k\"] = \"zz\"\n    return d[\"k\"] + 1\n",
            "stores a 'str' into a collection whose elements are 'int'",
        ),
    ];
    for (source, needle) in cases {
        let err = try_compile(source).expect_err("must be refused");
        assert!(err.contains(needle), "expected `{needle}` in: {err}");
    }
}

/// A scalar stored where another kind is declared is refused, since the place
/// is read as what it declares. An int passed to `def g(s: Optional[str])` was
/// read as a string offset and `print(s)` printed an empty line, `x = 5` then
/// `x = "a"` printed the string's offset (21), and a str passed to an `int`
/// parameter its offset too. CPython keeps each value whatever the annotation
/// says, printing 5, a, and x.
#[test]
fn scalars_of_another_kind_than_declared_are_refused() {
    let header = "from typing import Optional\n\nclass C:\n    def m(self, s: str) -> None:\n        print(s)\n\nclass P:\n    def __init__(self, name: str) -> None:\n        self.name = name\n\ndef g(s: Optional[str]) -> None:\n    print(s)\n\ndef h(s: str) -> None:\n    print(s)\n\ndef i(n: int) -> None:\n    print(n)\n\ndef b(t: bytes) -> None:\n    print(t)\n\ndef f() -> None:\n";
    let cases = [
        (
            "g(5)",
            "argument 1 of g() is a 'int', where 'Optional[str]' is declared",
        ),
        (
            "g(True)",
            "argument 1 of g() is a 'bool', where 'Optional[str]' is declared",
        ),
        (
            "h(5)",
            "argument 1 of h() is a 'int', where 'str' is declared",
        ),
        (
            "h(b\"x\")",
            "argument 1 of h() is a 'bytes', where 'str' is declared",
        ),
        (
            "i(\"x\")",
            "argument 1 of i() is a 'str', where 'int' is declared",
        ),
        (
            "b(3)",
            "argument 1 of b() is a 'int', where 'bytes' is declared",
        ),
        (
            "C().m(5)",
            "argument 1 of C.m() is a 'int', where 'str' is declared",
        ),
        (
            "C().m(2.5)",
            "argument 1 of C.m() is a 'float', where 'str' is declared",
        ),
        (
            "P(9)",
            "argument 1 of P() is a 'int', where 'str' is declared",
        ),
        (
            "fn = h\n    fn(5)",
            "argument 1 to 'fn' is a 'int', where 'str' is declared",
        ),
        (
            "v: str = 5",
            "the value assigned to 'v' is a 'int', where 'str' is declared",
        ),
        (
            "v: Optional[str] = 5",
            "the value assigned to 'v' is a 'int', where 'Optional[str]' is declared",
        ),
        (
            "x = 5\n    x = \"a\"\n    print(x)",
            "the value assigned to 'x' is a 'str'",
        ),
    ];
    for (body, needle) in cases {
        let src = format!("{header}    {body}\n");
        let err = try_compile(&src).expect_err(body);
        assert!(
            err.contains(needle),
            "expected `{needle}` for `{body}` in: {err}"
        );
    }

    // A field is typed by what its class stores in it.
    let field = "class P:\n    def __init__(self) -> None:\n        self.name: str = 5\n";
    let err = try_compile(field).expect_err("a field");
    assert!(
        err.contains("the value assigned to '.name' is a 'int', where 'str' is declared"),
        "{err}"
    );

    // What does fit still runs: None or a str into an optional string, an int
    // into an optional int, a string rebinding a local that started as None.
    let fits = dedent(
        r#"
        from typing import Optional

        def g(s: Optional[str]) -> None:
            print(s)

        def k(n: Optional[int]) -> None:
            print(n)

        if __name__ == "__main__":
            g(None)
            g("a")
            k(3)
            k(None)
            x = None
            x = "b"
            print(x)
        "#,
    );
    assert_eq!(run_main(&fits, "", &[]).stdout, "None\na\n3\nNone\nb\n");
}

/// An int or bool stored where a float is declared, or a bool where an int is,
/// is refused: the place holds the declared kind, so it printed `5.0` for
/// `f(5)` with `x: float`, `0.0` for `x: float = 0`, `[2.0]` for an int
/// appended to a `list[float]`, and `1` for `True` passed to an `int`
/// parameter, where CPython keeps the value and prints 5, 0, [2], and True.
/// Where only the number is used (a comparison, arithmetic, a `math` function,
/// a `timedelta`), the int converts with CPython's answer. A module constant
/// annotated `float` and given an int failed validation, and one annotated
/// `Optional[int]` printed its cell's address (65536 for 3).
#[test]
fn a_number_stored_where_another_kind_is_declared_is_refused() {
    let header = "from typing import List, Optional\n\nclass K:\n    def __init__(self) -> None:\n        self.x = 0.5\n\ndef f(x: float) -> None:\n    print(x)\n\ndef i(n: int) -> None:\n    print(n)\n\ndef g() -> None:\n";
    let cases = [
        ("f(5)", "the int 5 is stored where 'float' is declared"),
        (
            "n = 3\n    f(n)",
            "an int is stored where 'float' is declared",
        ),
        ("f(True)", "a bool is stored where 'float' is declared"),
        ("i(True)", "a bool is stored where 'int' is declared"),
        (
            "x: float = 0",
            "the int 0 is stored where 'float' is declared",
        ),
        (
            "o: Optional[float] = 3",
            "is stored where 'Optional[float]' is declared",
        ),
        (
            "xs: List[float] = []\n    xs.append(2)",
            "the int 2 is stored where 'float' is declared",
        ),
        (
            "n = 0\n    n = True",
            "a bool is stored where 'int' is declared",
        ),
        (
            "k = K()\n    k.x = 1",
            "the int 1 is stored where 'float' is declared",
        ),
    ];
    for (body, needle) in cases {
        let src = format!("{header}    {body}\n");
        let err = try_compile(&src).expect_err(body);
        assert!(
            err.contains(needle),
            "expected `{needle}` for `{body}` in: {err}"
        );
    }
    let returned = "def r() -> float:\n    return 1\n";
    let err = try_compile(returned).expect_err("a return");
    assert!(
        err.contains("the int 1 is stored where 'float' is declared"),
        "{err}"
    );
    let constant = "RATE: float = 2\n\ndef r() -> float:\n    return RATE\n";
    let err = try_compile(constant).expect_err("a module constant");
    assert!(
        err.contains("module-level 'RATE' is declared 'float' and its value is a 'int'"),
        "{err}"
    );

    let numeric = dedent(
        r#"
        import math
        from datetime import timedelta
        from typing import Optional

        LIMIT: Optional[int] = 3

        if __name__ == "__main__":
            x = 2.5
            print(x > 1, 1 < x, x == 2, x * 2, 3 - x, x / 2, math.sqrt(9), math.pow(2, 3))
            print(repr(timedelta(days=1, hours=2)), timedelta(hours=1) * 2, LIMIT)
            print(float(3), int(2.5), True + 1)
        "#,
    );
    assert_eq!(
        run_main(&numeric, "", &[]).stdout,
        "True True False 5.0 0.5 1.25 3.0 8.0\ndatetime.timedelta(days=1, seconds=7200) 2:00:00 3\n3.0 2 2\n"
    );
}

/// An int passed to a float parameter is refused, since the parameter would
/// hold it as a float where CPython keeps the int (`g(1)` returning `x` gives
/// 1 there, not 1.0). Passed as floats, the arguments compute as CPython's do.
/// The int argument once failed validation, blamed on code generation.
#[test]
fn an_int_argument_to_a_float_parameter_is_refused() {
    let src = dedent(
        r#"
        def g(x: float) -> float:
            return x * 2

        def f() -> float:
            n = 3
            return g(1.0) + g(float(n))
        "#,
    );
    assert_eq!(call_f64(&src, "f"), 8.0);
    for (call, needle) in [
        ("g(1)", "the int 1 is stored where 'float' is declared"),
        ("g(n)", "an int is stored where 'float' is declared"),
    ] {
        let refused = src.replace("g(1.0) + g(float(n))", call);
        let err = try_compile(&refused).expect_err(call);
        assert!(
            err.contains(needle),
            "expected `{needle}` for `{call}` in: {err}"
        );
    }
}

/// A `for` loop over a set walked its hash table as a list, so the loop bound
/// arbitrary words (`for x in {1, 9, 17}` summed to 37855888 through a
/// parameter), and a comprehension over a set built nothing (its sum was 0).
/// Every walk of a set now visits its members in CPython's order.
#[test]
fn iterating_a_set_visits_its_members() {
    let src = dedent(
        r#"
        from typing import Set

        def total(s: Set[int]) -> int:
            r = 0
            for x in s:
                r = r + x
            return r

        def through_a_parameter() -> int:
            return total({1, 9, 17})

        def in_order() -> int:
            s = {1, 9, 17}
            r = 0
            for x in s:
                r = r * 100 + x
            return r

        def comprehension() -> int:
            s = {1, 9, 17}
            return sum([x for x in s])

        def builtins() -> int:
            s = {5, 3, 8}
            return sum(s) * 100 + max(s) * 10 + min(s) + sorted(s)[1] * 1000
        "#,
    );
    assert_eq!(call_i32(&src, "through_a_parameter"), 27);
    assert_eq!(call_i32(&src, "in_order"), 10917);
    assert_eq!(call_i32(&src, "comprehension"), 27);
    assert_eq!(call_i32(&src, "builtins"), 6683);
}

/// Walking a tuple read every member at one type: `sorted((1, "a"))`
/// answered `[1, 9]` (the string's address sorted as an int), `sum` added the
/// address, and `for x in (1, "a")` read out of bounds. A walk over a tuple
/// whose members differ is refused now; one whose members agree walks as a
/// list does.
#[test]
fn walking_a_tuple_of_mixed_types_is_refused() {
    for src in [
        "def f() -> str:\n    return str(sorted((1, \"a\")))\n",
        "def f() -> int:\n    return sum((1, \"a\"))\n",
        "def f() -> int:\n    n = 0\n    for x in (1, \"a\"):\n        n += 1\n    return n\n",
    ] {
        refused(src, "members have different types");
    }
    let uniform = dedent(
        r#"
        def f() -> str:
            t = (3, 1, 2)
            out = ""
            for x in t:
                out = out + str(x)
            return out + str(sorted(t)) + str(sum(t)) + str([y * 2 for y in t])
        "#,
    );
    assert_eq!(call_str(&uniform, "f"), "312[1, 2, 3]6[6, 2, 4]");
}

/// `in` scanned a list at the needle's type, so `"a" in [1]` loaded the int
/// as a string pointer and `1 in [1.0]` read the float's low word; both
/// trapped. A tuple is searched position by position, each member at its
/// own type, and `tuple.index` of a missing value raises ValueError instead
/// of trapping.
#[test]
fn membership_compares_at_the_elements_type() {
    let src = dedent(
        r#"
        def members() -> str:
            xs = [1.0, 2.0]
            ys = [1, 2]
            zs = ["a", "b"]
            t = (1, "a", 2.5)
            return str(1 in xs) + str(2.0 in ys) + str(2.5 in ys) + str(1 in zs) + str("a" in ys) + str(True in ys) + str("a" in t) + str(2 in t) + str(1.0 in t) + str(t.count(1))

        def missing() -> int:
            t = (1, "a")
            try:
                return t.index("b")
            except ValueError:
                return -1
        "#,
    );
    assert_eq!(
        call_str(&src, "members"),
        "TrueTrueFalseFalseFalseTrueTrueFalseTrue1"
    );
    assert_eq!(call_i32(&src, "missing"), -1);
}

/// A runtime str was indexed by UTF-8 bytes: `len("aßc")` built at run time
/// was 4, `s[1]` half of the `ß`, `s.find("c")` 3, a slice could cut a
/// character, and `center` with a multi-byte fill trapped. A comprehension
/// over any runtime str read its text as a list header and trapped. Each
/// expected value is CPython's.
#[test]
fn strings_count_code_points() {
    let src = dedent(
        r#"
        def f(n: int) -> str:
            s = str(n)[0:0] + "aßc"
            return str(len(s)) + s[1] + s[-2] + "|" + s[1:3] + "|" + s[::-1] + s[::2] + "|" + str(s.find("c")) + str(s.index("c")) + "|" + s.center(6, "é") + s.ljust(5, "*") + "|" + str([c for c in s])
        "#,
    );
    assert_eq!(
        call_str_1(&src, "f", 1),
        "3ßß|ßc|cßaac|22|éaßcééaßc**|['a', 'ß', 'c']"
    );
}

/// Case methods and predicates folded on a literal used Rust's rules where
/// CPython's differ: `title()` started a word only after whitespace,
/// `capitalize()` uppercased where CPython titlecases, `strip()` kept the
/// `\x1c` separators, `"123".isupper()` was True, and a folded `index()` of a
/// missing substring answered 0. At run time a non-ASCII character trapped
/// in a case method and failed every predicate.
#[test]
fn case_methods_and_predicates_follow_cpython() {
    let src = dedent(
        r#"
        def literal() -> str:
            return "hello-world 3rd".title() + "|" + "ǆemal".capitalize() + "|" + "\x1chi\x1c".strip() + "|" + str("123".isupper()) + "|" + str("aßc".find("c"))

        def runtime(n: int) -> str:
            s = str(n)[0:0] + "straße ΑΣ é"
            return s.upper() + "|" + s.lower() + "|" + s.title() + "|" + str(s[10].isalpha())

        def missing() -> int:
            try:
                return "abc".index("z")
            except ValueError:
                return -1
        "#,
    );
    assert_eq!(
        call_str(&src, "literal"),
        "Hello-World 3Rd|\u{1c5}emal|hi|False|2"
    );
    assert_eq!(
        call_str_1(&src, "runtime", 1),
        "STRASSE \u{391}\u{3a3} \u{c9}|stra\u{df}e \u{3b1}\u{3c2} \u{e9}|Stra\u{df}e \u{391}\u{3c2} \u{c9}|True"
    );
    assert_eq!(call_i32(&src, "missing"), -1);
}

/// A dataclass's generated `__repr__` quoted a str field without escaping it
/// and was not generated for a float or collection field; it renders each
/// field with `repr()`, as CPython's does.
#[test]
fn dataclass_repr_renders_each_field_with_repr() {
    let src = dedent(
        r#"
        from dataclasses import dataclass
        from typing import List

        @dataclass
        class P:
            x: int
            y: float
            name: str
            tags: List[str]

        def f() -> str:
            return str(P(1, 2.5, "it's", ["a"])) + repr([P(2, 0.5, "q", [])])
        "#,
    );
    assert_eq!(
        call_str(&src, "f"),
        "P(x=1, y=2.5, name=\"it's\", tags=['a'])[P(x=2, y=0.5, name='q', tags=[])]"
    );
}

/// A range loop counts in a local of its own: counting in the target left it
/// at the stop value after the loop (CPython leaves the last value), set it
/// for an empty range, and let the body's assignments to it change the
/// iteration. A `for` over a value that is not iterable is refused; it was
/// counted down as a length.
#[test]
fn range_loop_target_is_the_last_value() {
    let src = dedent(
        r#"
        def f() -> int:
            i = 0
            for i in range(3):
                pass
            j = 7
            for j in range(10, 0, -3):
                pass
            k = 5
            for k in range(0):
                pass
            n = 0
            for m in range(4):
                n += 1
                m += 10
            return i * 1000 + j * 100 + k * 10 + n
        "#,
    );
    assert_eq!(call_i32(&src, "f"), 2154);
    refused(
        "def f() -> int:\n    t = 0\n    for x in 5:\n        t += 1\n    return t\n",
        "a 'for' loop over a value of type 'int' is not supported",
    );
}

/// After a `zip()` cut short by a later argument, the targets hold the last
/// whole tuple: the first target was bound before the round was known to
/// complete.
#[test]
fn zip_targets_keep_the_last_whole_tuple() {
    let src =
        "def f() -> int:\n    a = 0\n    b = 0\n    for a, b in zip([1, 2, 3], [9]):\n        \
               pass\n    return a * 100 + b\n";
    assert_eq!(call_i32(src, "f"), 109);
}

/// A generator yielding text is typed str; it was typed int, so its
/// consumers read each string's address.
#[test]
fn string_generators_yield_strings() {
    let src = dedent(
        r#"
        def words():
            yield "a"
            yield "bc"

        def f() -> str:
            out = ""
            for w in words():
                out += w
            return out + str(len([w for w in words()]))
        "#,
    );
    assert_eq!(call_str(&src, "f"), "abc2");
}

/// A generator object whose class the generator pass cannot see where it is
/// iterated is refused; it was walked as a list header.
#[test]
fn untracked_generator_iteration_is_refused() {
    refused(
        "def gen():\n    yield 1\n\nclass Box:\n    def make(self):\n        return gen()\n\n\
         def f() -> int:\n    t = 0\n    for v in Box().make():\n        t += v\n    return t\n",
        "iterating the generator 'gen()' here is not supported",
    );
}

/// A class variable read through an instance reads the class's (or the
/// subclass's own): it was laid out as an instance field nothing set, so
/// `self.label` trapped on a string and read 0 for an int. Assigning one
/// through its class's name from a function rebinds it for every reader; it
/// was refused, and a constant one was inlined at every read.
#[test]
fn class_variables_through_instances_and_writes() {
    let src = dedent(
        r#"
        class Counter:
            created = 0
            label = "c"

            def __init__(self) -> None:
                Counter.created += 1
                self.id = Counter.created

            def describe(self) -> str:
                return self.label + str(self.id) + "/" + str(self.created)

        class Sub(Counter):
            label = "s"

        def f() -> str:
            a = Counter()
            b = Sub()
            return a.describe() + "," + b.describe() + "," + str(Sub.created)
        "#,
    );
    assert_eq!(call_str(&src, "f"), "c1/2,s2/2,2");
    refused(
        "class A:\n    n = 0\n\nclass B(A):\n    pass\n\ndef f() -> int:\n    B.n = 1\n    return 0\n",
        "gives 'B' an attribute of its own that shadows 'A.n'",
    );
}

/// `sorted()` of instances compared their addresses, so a list sorted by the
/// order its members were allocated in: `sorted([P(2), P(1)])` kept P(2)
/// first. It orders by the class's `__lt__` now, the only comparison
/// CPython's sort makes.
#[test]
fn sorted_instances_order_by_lt() {
    let src = dedent(
        r#"
        class P:
            def __init__(self, v: int) -> None:
                self.v = v

            def __lt__(self, other: "P") -> bool:
                return self.v < other.v

        def f() -> int:
            a = P(2)
            b = P(1)
            c = P(3)
            xs: list[P] = sorted([a, b, c])
            ys: list[P] = sorted([a, b, c], reverse=True)
            return xs[0].v * 100 + xs[2].v * 10 + ys[0].v
        "#,
    );
    assert_eq!(call_i32(&src, "f"), 133);
}

/// A comprehension over a tuple of floats read each element as an int word
/// (`[0, 0]`), and one over a list of tuples bound its targets to the tuple's
/// pointer.
#[test]
fn comprehensions_bind_typed_elements() {
    let src = dedent(
        r#"
        def f() -> str:
            t = (1.5, 2.5)
            pairs = [(1, "a"), (2, "b")]
            return str([x * 2 for x in t]) + str([s + str(n) for n, s in pairs]) + str([p for p in pairs])
        "#,
    );
    assert_eq!(
        call_str(&src, "f"),
        "[3.0, 5.0]['a1', 'b2'][(1, 'a'), (2, 'b')]"
    );
}

/// A method call that leaves out defaulted parameters produced an invalid
/// module (the call site never filled them in), and a generator walking a
/// dict or a set by a suspending loop read `d[0]`, `d[1]`, ... instead of its
/// keys.
#[test]
fn method_defaults_and_generators_over_dicts() {
    let src = dedent(
        r#"
        class C:
            def m(self, n: int = 5, s: str = "x") -> str:
                return s * n

            @classmethod
            def make(cls, k: int = 2) -> int:
                return k * 10

        def keys(d: dict[int, int]):
            for x in d:
                yield x

        def members(s: set[str]):
            for x in s:
                yield x

        def f() -> str:
            c = C()
            return (c.m() + c.m(2) + c.m(1, "y") + str(C.make())
                    + str([k for k in keys({5: 1, 7: 2})]) + str(sorted(members({"b", "a"}))))
        "#,
    );
    assert_eq!(call_str(&src, "f"), "xxxxxxxy20[5, 7]['a', 'b']");
}

/// Constructor arguments take a negative float for a float parameter, a class
/// variable's call gets its defaults and keywords, `format()` and an f-string
/// spec call `__format__`, a class variable read through its class is typed,
/// a negative keyword argument may be written out of order, and a long `+`
/// chain compiles in linear time (it took time exponential in its length).
#[test]
fn constructor_arguments_class_variables_and_format() {
    let src = dedent(
        r#"
        class P:
            def __init__(self, x: float, y: float = 2.0, label: str = "p") -> None:
                self.x = x
                self.y = y
                self.label = label

            def __format__(self, spec: str) -> str:
                return spec + ":" + self.label

            def total(self) -> float:
                return self.x + self.y


        class Q:
            origin = P(1.0)
            named = P(0.5, label="n")


        def f(a: int, b: int) -> int:
            return a * 10 + b


        def g() -> str:
            p = P(-5.0)
            s = "a" + "b" + "c" + "d" + "e" + "f" + "g" + "h" + "i" + "j" + "k" + "l" + "m" + "n" + "o" + "p" + "q" + "r" + "s" + "t" + "u" + "v" + "w" + "x" + "y" + "z" + "0" + "1" + "2" + "3" + "4" + "5"
            return " ".join([str(p.total()), f"{p:>8}", format(p, "x"), str(Q.origin.total()),
                             Q.named.label, str(f(b=-1, a=2)), s])
        "#,
    );
    assert_eq!(
        call_str(&src, "g"),
        "-3.0 >8:p x:p 3.0 n 19 abcdefghijklmnopqrstuvwxyz012345"
    );
}

/// `super().__init__()` gets the defaults and keywords of the method it
/// reaches (it produced an invalid module when one was left out), an
/// optional string compares and converts by its text (`x == "ab"` answered
/// False, and `y: str = x` lost the text), and `__name__` is the module's.
#[test]
fn super_defaults_optional_strings_and_name() {
    let src = dedent(
        r#"
        from typing import Optional


        class A:
            def __init__(self, level: int = 7, name: str = "a") -> None:
                self.level = level
                self.name = name


        class B(A):
            def __init__(self) -> None:
                super().__init__()


        class C(A):
            def __init__(self) -> None:
                super().__init__(name="c")


        def same(x: Optional[str]) -> str:
            if x is None:
                return "none"
            y: str = x
            return y + "!" + str(y == "ab") + str(x == "ab") + str(x != "ab")


        def g() -> str:
            return " ".join([str(B().level), B().name, str(C().level), C().name, same("ab"), same("cd"),
                             same(None), __name__])
        "#,
    );
    assert_eq!(
        call_str(&src, "g"),
        "7 a 7 c ab!TrueTrueFalse cd!FalseFalseTrue none __main__"
    );
}

// ---------------------------------------------------------------------------
// The `__main__` block
// ---------------------------------------------------------------------------

/// The block's own statements are the program. `_start` used to call
/// `main()` and nothing else, so statements around that call never ran, and
/// a block with no `main` to call trapped: the generated entry point was a
/// `main` calling `main`, itself.
#[test]
fn main_block_statements_run() {
    let around = dedent(
        r#"
        def main():
            print("working...")

        if __name__ == "__main__":
            print("starting up")
            main()
            print("all done")
        "#,
    );
    let run = run_main(&around, "", &[]);
    assert_eq!(
        (run.stdout.as_str(), run.exit),
        ("starting up\nworking...\nall done\n", 0)
    );

    let no_main = dedent(
        r#"
        import sys


        def greet(name: str) -> str:
            return "Hello, " + name

        if __name__ == "__main__":
            for who in ["Ada", "Grace"]:
                print(greet(who))
            if len(sys.argv) > 1:
                print("args:", len(sys.argv))
            name = input()
            print(greet(name))
        "#,
    );
    let run = run_main(&no_main, "Linus\n", &["x"]);
    assert_eq!(
        (run.stdout.as_str(), run.exit),
        ("Hello, Ada\nHello, Grace\nargs: 2\nHello, Linus\n", 0)
    );

    let empty = "def f() -> int:\n    return 1\n\nif __name__ == \"__main__\":\n    pass\n";
    assert_eq!(run_main(empty, "", &[]).exit, 0);
}

/// The block is module code: assigning a module definition rebinds it for
/// every function, and a loop variable or a nested `def` there works too.
#[test]
fn main_block_assigns_module_definitions() {
    let src = dedent(
        r#"
        COUNT = 0
        NAMES: list[str] = []


        def bump(n: int):
            global COUNT
            COUNT += n


        def report() -> str:
            return str(COUNT) + " " + ",".join(NAMES)

        if __name__ == "__main__":
            bump(2)
            COUNT = COUNT + 10
            NAMES.append("x")
            print(report())
            total = 0
            for i in range(4):
                total += i
            print(total, COUNT)

            def double(x: int) -> int:
                return x * 2
            print(double(21))
        "#,
    );
    assert_eq!(run_main(&src, "", &[]).stdout, "12 x\n6 12\n42\n");
}

/// An exception the block does not catch, `sys.exit()`, and a log record
/// made in the block (whose function CPython names `<module>`).
#[test]
fn main_block_raises_exits_and_logs_as_module_code() {
    let raises = dedent(
        r#"
        def check(n: int) -> int:
            if n < 0:
                raise ValueError("negative: " + str(n))
            return n

        if __name__ == "__main__":
            print(check(3))
            try:
                check(-1)
            except ValueError as e:
                print("caught", e)
            print(check(-2))
            print("never")
        "#,
    );
    let run = run_main(&raises, "", &[]);
    assert_eq!(run.stdout, "3\ncaught negative: -1\n");
    assert_eq!(run.stderr, "ValueError: negative: -2\n");
    assert_eq!(run.exit, 1);

    let exits = dedent(
        r#"
        import sys


        def main() -> int:
            print("hi")
            return 3

        if __name__ == "__main__":
            sys.exit(main())
        "#,
    );
    let run = run_main(&exits, "", &[]);
    assert_eq!((run.stdout.as_str(), run.exit), ("hi\n", 3));

    let logs = dedent(
        r#"
        import logging


        def work():
            logging.warning("in work")

        if __name__ == "__main__":
            logging.basicConfig(format="%(funcName)s:%(lineno)d %(message)s")
            logging.warning("at top")
            work()
        "#,
    );
    assert_eq!(
        run_main(&logs, "", &[]).stderr,
        "<module>:9 at top\nwork:5 in work\n"
    );
}

/// Only the program's own block runs: an imported module's is skipped, as
/// its `__name__` is not `"__main__"`, and an `else` there, which would run
/// at import, is refused.
#[test]
fn imported_modules_main_block_does_not_run() {
    let lib = dedent(
        r#"
        def twice(x: int) -> int:
            return 2 * x

        if __name__ == "__main__":
            print("lib's own block")
        "#,
    );
    let main = dedent(
        r#"
        from lib import twice

        if __name__ == "__main__":
            print(twice(21))
        "#,
    );
    let wasm = try_compile_multi(&[("main.py", &main), ("lib.py", &lib)]).expect("compiles");
    let (instance, mut store) = instantiate_wasm_with(&wasm, Host::with_input("", &[]));
    instance
        .get_typed_func::<(), ()>(&store, "_start")
        .expect("an exported _start")
        .call(&mut store, ())
        .expect("runs");
    assert_eq!(
        String::from_utf8(store.data().stdout.clone()).unwrap(),
        "42\n"
    );

    let lib_else = format!("{lib}else:\n    print(\"imported\")\n");
    let err = try_compile_multi(&[("main.py", &main), ("lib.py", &lib_else)]).unwrap_err();
    assert!(err.contains("the 'else' of an 'if __name__"), "{err}");
}

/// A definition after the block is made before `_start` runs, where CPython
/// has not made it yet when the block runs: the block may not reach one. One
/// it does not reach is an ordinary function.
#[test]
fn main_block_and_definitions_after_it() {
    let unused = dedent(
        r#"
        def main():
            print("m")

        if __name__ == "__main__":
            main()


        def later() -> int:
            return 7
        "#,
    );
    assert_eq!(run_main(&unused, "", &[]).stdout, "m\n");
    assert_eq!(call_i32(&unused, "later"), 7);

    // CPython: NameError: name 'later' is not defined, raised from main().
    let reached = unused.replace("print(\"m\")", "print(later())");
    let err = try_compile(&reached).unwrap_err();
    assert!(
        err.contains("uses 'later', which is defined after it"),
        "{err}"
    );

    // CPython: NameError: name 'LIMIT' is not defined.
    let variable = "if __name__ == \"__main__\":\n    print(LIMIT)\n\nLIMIT = 10\n";
    let err = try_compile(variable).unwrap_err();
    assert!(err.contains("uses 'LIMIT'"), "{err}");
}

/// What the block cannot do as a function: rebind a module function (other
/// functions would go on calling the original), or `return` (CPython's
/// SyntaxError).
#[test]
fn main_block_refusals() {
    let rebinds =
        "def f() -> int:\n    return 1\n\nif __name__ == \"__main__\":\n    f = 3\n    print(f)\n";
    let err = try_compile(rebinds).unwrap_err();
    assert!(err.contains("rebinds 'f'"), "{err}");

    let returns = "if __name__ == \"__main__\":\n    if 1 > 0:\n        return\n";
    let err = try_compile(returns).unwrap_err();
    assert!(err.contains("'return' outside a function"), "{err}");
}

/// `next()` of an exhausted iterator raises StopIteration (it answered 0):
/// caught where a `try` catches it, ending the caller's iteration when a
/// `__next__` calls it, and RuntimeError in a generator's body (PEP 479).
#[test]
fn next_raises_stop_iteration() {
    let run = run_main(
        &dedent(
            r#"
            class Count:
                def __init__(self, n: int):
                    self.i = 0
                    self.n = n
                def __iter__(self) -> "Count":
                    return self
                def __next__(self) -> int:
                    if self.i >= self.n:
                        raise StopIteration
                    self.i += 1
                    return self.i

            class Wrap:
                def __init__(self, inner: Count):
                    self.inner = inner
                def __iter__(self) -> "Wrap":
                    return self
                def __next__(self) -> int:
                    return next(self.inner) * 10

            class Safe:
                def __init__(self, inner: Count):
                    self.inner = inner
                    self.done = False
                def __iter__(self) -> "Safe":
                    return self
                def __next__(self) -> int:
                    try:
                        return next(self.inner)
                    except StopIteration:
                        if self.done:
                            raise StopIteration
                        self.done = True
                        return -1

            def pairs(c: Count):
                while True:
                    a = next(c)
                    yield a

            def careful(c: Count):
                while True:
                    try:
                        a = next(c)
                    except StopIteration:
                        return
                    yield a

            if __name__ == "__main__":
                print([x for x in Wrap(Count(3))])
                print([x for x in Safe(Count(2))])
                print(list(careful(Count(3))))
                try:
                    for x in pairs(Count(2)):
                        print("got", x)
                except RuntimeError as e:
                    print("RuntimeError:", e)
                c = Count(1)
                print(next(c))
                try:
                    next(c)
                except StopIteration as e:
                    print("stop", repr(e), e.args)
                print(type(careful(Count(0))))
                g = careful(Count(0))
                try:
                    next(g)
                except StopIteration:
                    print("gen stop")
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"[10, 20, 30]
[1, 2, -1]
[1, 2, 3]
got 1
got 2
RuntimeError: generator raised StopIteration
1
stop StopIteration() ()
<class 'generator'>
gen stop
"#
    );
}

/// A type flag in a scoped group replaces the pattern's (`_combine_flags`): `(?u:\w)` in an ASCII pattern matches Unicode word characters. The ASCII flag was kept, so it matched ASCII ones.
#[test]
fn re_scoped_type_flags() {
    let run = run_main(
        &dedent(
            r#"
            import re

            if __name__ == "__main__":
                print(re.compile(r"(?a:\w)(\w)").findall("éé aé"))
                print(re.compile(r"(?a)(?u:\w)+").findall("é1 x"))
                print(re.compile(rb"(?a:\w)+").findall(b"ab"))
                print(re.compile(r"(?i)(?a:\w)").findall("K\u212a"))
                print(re.findall(r"(?a:\b)x", "éx"))
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"['é']
['é1', 'x']
[b'ab']
['K']
['x']
"#
    );
}

/// A closure passed where a parameter is declared `Callable[[...], R]` returns an `R`: `lambda m: m.group() + "!"` as `re.sub`'s `repl` was refused, since its result was typed with no classes in view, and one returning another type than `R` compiled and faulted, the result read as a string.
#[test]
fn a_lambda_result_is_typed_from_its_callable_parameter() {
    let run = run_main(
        &dedent(
            r#"
            import re
            from typing import Callable

            def apply(f: Callable[[int], str], x: int) -> str:
                return f(x)

            def twice(f: Callable[[str], str], s: str) -> str:
                return f(f(s))

            WORD = re.compile(r"[a-z]+")

            def shout(s: str) -> str:
                p = re.compile(r"[a-z]+")
                return p.sub(lambda m: m.group().upper() + "!", s)

            if __name__ == "__main__":
                print(re.sub(r"\d+", lambda m: m.group() + "!", "1 22"))
                print(re.compile(rb"\d+").sub(lambda m: m.group() + b"!", b"1 22"))
                print(WORD.subn(lambda m: m.group().upper(), "ab 1 cd"))
                print(apply(lambda n: str(n) + "?", 4))
                print(twice(lambda s: s + s[0], "ab"))
                print(shout("ab 1 cd"))
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "1! 22!\nb'1! 22!'\n('AB 1 CD', 2)\n4?\nabaa\nAB! 1 CD!\n"
    );

    for body in [
        r#"re.sub(r"\d+", lambda m: len(m.group()), "1 22")"#,
        r#"apply(lambda n: n + 1, 4)"#,
    ] {
        let source = dedent(&format!(
            r#"
            import re
            from typing import Callable

            def apply(f: Callable[[int], str], x: int) -> str:
                return f(x)

            def run() -> str:
                return {body}
            "#
        ));
        let err = try_compile(&source).expect_err("a result that is not the declared one");
        assert!(
            err.contains("a 'int' is returned from a function declared to return 'str'"),
            "{body}: {err}"
        );
    }
}

/// `list.index` and `list.remove` each raise their own message; they had each
/// other's.
#[test]
fn list_index_and_remove_raise_their_own_message() {
    let run = run_main(
        &dedent(
            r#"
            if __name__ == "__main__":
                try:
                    [1].index(5)
                except ValueError as e:
                    print(e)
                try:
                    ["a"].index("b")
                except ValueError as e:
                    print(e)
                try:
                    [1.5].index(2.5)
                except ValueError as e:
                    print(e)
                try:
                    [1].remove(5)
                except ValueError as e:
                    print(e)
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "5 is not in list\n'b' is not in list\n2.5 is not in list\nlist.remove(x): x not in list\n"
    );
}

/// A class whose `__init__` comes from its second base takes that signature:
/// `C()` left the defaulted arguments out, an invalid module.
#[test]
fn an_init_from_a_second_base_fills_its_defaults() {
    let run = run_main(
        &dedent(
            r#"
            class U:
                def __init__(self, a: int = 7) -> None:
                    self.data = a
            class Mixin:
                def hello(self) -> str:
                    return "hi"
            class C(Mixin, U):
                pass
            if __name__ == "__main__":
                c = C()
                print(c.hello(), c.data, C(3).data)
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stdout, "hi 7 3\n");
}

/// A tuple sort key whose members the key's function could not type was
/// compared member by member as bare words: a string by its address, a float
/// by half its bits. The names came out in the order their strings were
/// allocated in. The members are typed from what the lambda captured, and
/// a key with a member of no known type is refused.
#[test]
fn a_tuple_sort_key_through_a_captured_object_compares_its_members() {
    let run = run_main(
        &dedent(
            r#"
            from typing import Dict, List


            class Book:
                def __init__(self) -> None:
                    self.by_student: Dict[str, List[float]] = {}

                def add(self, name: str, score: float) -> None:
                    if name not in self.by_student:
                        self.by_student[name] = []
                    self.by_student[name].append(score)

                def average(self, name: str) -> float:
                    scores = self.by_student[name]
                    return sum(scores) / len(scores)


            def ranked(book: Book) -> List[str]:
                return sorted(book.by_student, key=lambda n: (-book.average(n), n))


            if __name__ == "__main__":
                b = Book()
                b.add("Bob", 81.5)
                b.add("Ada", 91.75)
                b.add("Cy", 81.5)
                b.add("Dee", 59.75)
                print(ranked(b))
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stdout, "['Ada', 'Bob', 'Cy', 'Dee']\n");
}

/// `json.loads` of an integer where a float is declared gave the float
/// (`1.0`, where CPython keeps the int `1`), and an `object_hook` answering
/// a bool where an int is declared gave `1` (CPython keeps `True`). Each is
/// now the `TypeError` any value of another kind than declared raises, as
/// `check_widening` refuses `f(5)` for a float parameter. Every other line is
/// CPython's answer for the same source.
#[test]
fn json_loads_refuses_an_int_where_a_float_is_declared() {
    let run = run_main(
        &dedent(
            r#"
            import json
            from typing import Optional


            def as_flag(d: dict[str, int]) -> bool:
                return d["v"] == 1


            def main() -> None:
                for doc in ["1", "-0", "1.0", "1e2", "-2.5E-1", "NaN"]:
                    try:
                        x: float = json.loads(doc)
                        print(x)
                    except TypeError as e:
                        print("TypeError:", e)
                try:
                    prices: dict[str, float] = json.loads('{"apple": 1.25, "pear": 2}')
                    print(prices)
                except TypeError as e:
                    print("TypeError:", e)
                try:
                    maybe: list[Optional[float]] = json.loads("[null, 0.5, 3]")
                    print(maybe)
                except TypeError as e:
                    print("TypeError:", e)
                try:
                    n: int = json.loads("2.0")
                    print(n)
                except TypeError as e:
                    print("TypeError:", e)
                try:
                    f: int = json.loads('{"v": 1}', object_hook=as_flag)
                    print(f)
                except TypeError as e:
                    print("TypeError:", e)


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "TypeError: json.loads(): the value at char 0 is an int, where float is declared\n\
         TypeError: json.loads(): the value at char 0 is an int, where float is declared\n\
         1.0\n\
         100.0\n\
         -0.25\n\
         nan\n\
         TypeError: json.loads(): the value at char 24 is an int, where float is declared\n\
         TypeError: json.loads(): the value at char 12 is an int, where float is declared\n\
         TypeError: json.loads(): the value at char 0 is a float, where int is declared\n\
         TypeError: json.loads(): the object_hook's result for the object at char 0 is a bool, where int is declared\n"
    );
}

/// A loop over a list, dict, or set changed while the loop runs walked a copy
/// or a length read once: appending to a list stopped at its old end,
/// removing from one read slots past the new end, and a dict or set changed
/// by the loop never raised CPython's `RuntimeError`. Each walk now steps as
/// CPython's iterator does, in a `for` statement, a dict view's loop, a
/// generator's loop (whose collection the code resuming it can change), and
/// a comprehension (whose result grows past the size counted when its
/// source does). Every line is CPython's output for the same source.
#[test]
fn loops_see_what_is_done_to_the_collection_they_walk() {
    let run = run_main(
        &dedent(
            r#"
            from typing import Iterator


            def lists() -> None:
                xs = [1, 2, 3]
                for x in xs:
                    if x < 5:
                        xs.append(x + 3)
                print(xs)
                ys = [1, 2, 3, 4]
                seen: list[int] = []
                for y in ys:
                    seen.append(y)
                    ys.remove(y)
                print(seen, ys)


            def dicts() -> None:
                d = {1: 1, 2: 2}
                n = 0
                try:
                    for k in d:
                        n += 1
                        if n < 5:
                            d[k + 10] = 0
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(n, d)
                gone = {1: 1, 2: 2, 3: 3}
                seen: list[int] = []
                try:
                    for k in gone:
                        seen.append(k)
                        del gone[k]
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(seen)
                later = {1: 1, 2: 2, 3: 3}
                got: list[int] = []
                for k in later:
                    got.append(k)
                    if k == 1:
                        del later[3]
                        later[4] = 4
                print(got)
                same = {1: 1, 2: 2}
                for k in same:
                    same[k] = same[k] * 10
                print(same)
                floats = {1.5: 1, 2.5: 2}
                fl: list[float] = []
                try:
                    for kf in floats:
                        fl.append(kf)
                        floats[kf + 10.0] = 0
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(fl)


            def sets() -> None:
                s = {1, 2}
                n = 0
                try:
                    for v in s:
                        n += 1
                        if n < 5:
                            s.add(v + 10)
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(n, sorted(s))
                t = {1, 2, 3}
                seen: list[int] = []
                for x in t:
                    seen.append(x)
                    if x == 1:
                        t.remove(3)
                        t.add(4)
                print(seen)


            def views() -> None:
                d = {1: 1}
                seen: list[int] = []
                try:
                    for k, v in d.items():
                        seen.append(k)
                        d[k + 1] = v
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(seen)
                w = {1: 10, 2: 20}
                vals: list[int] = []
                try:
                    for v in w.values():
                        vals.append(v)
                        w.pop(2, 0)
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(vals)


            def walk(d: dict[int, int]) -> Iterator[int]:
                for k in d:
                    yield k


            def walk_set(s: set[int]) -> Iterator[int]:
                for x in s:
                    yield x


            def walk_list(xs: list[int]) -> Iterator[int]:
                for x in xs:
                    yield x


            def generators() -> None:
                d = {1: 1}
                seen: list[int] = []
                try:
                    for k in walk(d):
                        seen.append(k)
                        d[k + 1] = 0
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(seen)
                s = {1, 2, 3}
                got: list[int] = []
                for x in walk_set(s):
                    got.append(x)
                    if x == 1:
                        s.remove(3)
                        s.add(4)
                print(got)
                xs = [1, 2]
                out: list[int] = []
                for y in walk_list(xs):
                    out.append(y)
                    if y < 3:
                        xs.append(y + 2)
                print(out)


            def comprehensions() -> None:
                xs = [1, 2, 3]
                print([xs.pop() for x in xs])
                ys = [1, 2]
                print([y for y in ys if y > 5 or (len(ys) < 4 and ys.append(y + 10) is None) or True])
                e = {1: 1, 2: 2}
                try:
                    print([e.pop(k) for k in e])
                except RuntimeError as err:
                    print("RuntimeError:", err)
                s = {1, 2, 3}
                try:
                    print([s.pop() for v in s])
                except RuntimeError as err:
                    print("RuntimeError:", err)
                qd = {"q": 1, "r": 2}
                qs = {7, 8}
                print([w for w in qd], [n for n in qs], [k for row in [{1: 1}, {2: 2, 3: 3}] for k in row])


            if __name__ == "__main__":
                lists()
                dicts()
                sets()
                views()
                generators()
                comprehensions()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "[1, 2, 3, 4, 5, 6, 7]\n\
         [1, 3] [2, 4]\n\
         RuntimeError: dictionary changed size during iteration\n\
         1 {1: 1, 2: 2, 11: 0}\n\
         RuntimeError: dictionary changed size during iteration\n\
         [1]\n\
         [1, 2, 4]\n\
         {1: 10, 2: 20}\n\
         RuntimeError: dictionary changed size during iteration\n\
         [1.5]\n\
         RuntimeError: Set changed size during iteration\n\
         1 [1, 2, 11]\n\
         [1, 2, 4]\n\
         RuntimeError: dictionary changed size during iteration\n\
         [1]\n\
         RuntimeError: dictionary changed size during iteration\n\
         [10]\n\
         RuntimeError: dictionary changed size during iteration\n\
         [1]\n\
         [1, 2, 4]\n\
         [1, 2, 3, 4]\n\
         [3, 2]\n\
         [1, 2, 11, 12]\n\
         RuntimeError: dictionary changed size during iteration\n\
         RuntimeError: Set changed size during iteration\n\
         ['q', 'r'] [8, 7] [1, 2, 3]\n"
    );
}

/// A dict whose keys change during a loop over it without its size changing
/// raises at once: CPython's answer there depends on how its table is laid
/// out (for these two keys it walks on, then raises the same error). A set
/// changed by a function the loop calls, in a function nothing else makes
/// raise, traps where CPython raises, since no caller would look for the
/// exception.
#[test]
fn a_dict_renamed_in_a_loop_raises_at_once_and_a_change_through_a_call_traps() {
    let run = run_main(
        &dedent(
            r#"
            def renamed() -> list[str]:
                r = {"a": 1, "b": 2}
                names: list[str] = []
                try:
                    for k in r:
                        names.append(k)
                        r[k.upper()] = r.pop(k)
                except RuntimeError as e:
                    names.append(str(e))
                return names


            if __name__ == "__main__":
                print(renamed())
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "['a', 'dictionary keys changed during iteration']\n"
    );
    assert!(call_i32_traps(
        &dedent(
            r#"
            def touch(s: set[int]) -> None:
                s |= {99}


            def walk() -> int:
                s = {1, 2}
                n = 0
                for x in s:
                    touch(s)
                    n += 1
                return n
            "#,
        ),
        "walk",
    ));
}

/// An `OrderedDict`'s and a `deque`'s iterators raise their own errors: an
/// `OrderedDict` changed while a key is left raises `OrderedDict mutated
/// during iteration` (and one changed after its last key is handed out
/// does not), and a `deque` that changes size raises `deque mutated during
/// iteration`, even after its last element. Every line is CPython's output.
#[test]
fn ordered_dicts_and_deques_raise_their_own_errors_in_loops() {
    let run = run_main(
        &dedent(
            r#"
            from collections import OrderedDict, deque


            def ordered() -> None:
                d: OrderedDict[str, int] = OrderedDict()
                d["a"] = 0
                d["b"] = 1
                seen: list[str] = []
                try:
                    for k in d:
                        seen.append(k)
                        d["z"] = 0
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(seen)
                last: OrderedDict[str, int] = OrderedDict()
                last["a"] = 0
                last["b"] = 1
                got: list[str] = []
                for k2 in last:
                    got.append(k2)
                    if k2 == "b":
                        last["c"] = 2
                print(got, list(last))
                same: OrderedDict[str, int] = OrderedDict()
                same["a"] = 1
                same["b"] = 2
                for k3 in same:
                    same[k3] = same[k3] * 10
                print(list(same.items()))
                gone: OrderedDict[str, int] = OrderedDict()
                gone["a"] = 1
                gone["b"] = 2
                gone["c"] = 3
                order: list[str] = []
                try:
                    for k4, v4 in gone.items():
                        order.append(k4)
                        if k4 == "a":
                            gone.pop("c")
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(order)


            def queue() -> None:
                q: deque[int] = deque([1, 2])
                seen: list[int] = []
                try:
                    for x in q:
                        seen.append(x)
                        q.append(9)
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(seen)
                r: deque[int] = deque([1, 2])
                got: list[int] = []
                try:
                    for y in r:
                        got.append(y)
                        if y == 2:
                            r.popleft()
                except RuntimeError as e:
                    print("RuntimeError:", e)
                print(got)
                s: deque[int] = deque([1, 2, 3])
                for z in s:
                    s[0] = z
                print(list(s))


            if __name__ == "__main__":
                ordered()
                queue()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "RuntimeError: OrderedDict mutated during iteration\n\
         ['a']\n\
         ['a', 'b'] ['a', 'b', 'c']\n\
         [('a', 10), ('b', 20)]\n\
         RuntimeError: OrderedDict mutated during iteration\n\
         ['a']\n\
         RuntimeError: deque mutated during iteration\n\
         [1]\n\
         RuntimeError: deque mutated during iteration\n\
         [1, 2]\n\
         [3, 2, 3]\n"
    );
}

/// An empty list, set, or dict with no annotation read every element back
/// as an int word, so one filled with strs printed their addresses
/// (`seen = []; seen.append("z"); print(seen)` was `[45]`). It now takes the
/// types of the first value stored in it, a loop variable's included, and a
/// store the compiler cannot type is refused. Every line is CPython's output.
#[test]
fn an_empty_collection_takes_the_type_of_what_is_stored_in_it() {
    let run = run_main(
        &dedent(
            r#"
            from collections import OrderedDict, defaultdict, Counter, deque


            def lists() -> None:
                xs = ["a", "b"]
                seen = []
                for k in xs:
                    seen.append(k)
                print(seen, len(seen[0]))
                lit = []
                for p in ["p", "q"]:
                    lit.append(p)
                print(lit)
                direct = []
                direct.append("z")
                direct.insert(0, "y")
                print(direct, ", ".join(direct))
                fl = []
                fl.append(1.5)
                print(fl, sum(fl))
                pairs = []
                pairs.append((1, "one"))
                print(pairs)


            def dicts() -> None:
                d = {"a": 0, "b": 1}
                keys = []
                for k in d:
                    keys.append(k)
                print(keys)
                names = {}
                names["x"] = "ex"
                names["y"] = "why"
                print(names, names["x"])
                tags = set()
                tags.add("t")
                print(tags)


            def collections_loops() -> None:
                c = Counter("ab")
                ck = []
                for k in c:
                    ck.append(k)
                print(ck)
                q: deque[str] = deque(["x", "y"])
                qk = []
                for k2 in q:
                    qk.append(k2)
                print(qk)
                od: OrderedDict[str, int] = OrderedDict()
                od["a"] = 0
                ok = []
                for k3 in od:
                    ok.append(k3)
                print(ok)
                dd: defaultdict[str, int] = defaultdict(int)
                dd["a"] = 1
                dk = []
                for k4 in dd:
                    dk.append(k4)
                print(dk)


            if __name__ == "__main__":
                lists()
                dicts()
                collections_loops()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "['a', 'b'] 1\n\
         ['p', 'q']\n\
         ['y', 'z'] y, z\n\
         [1.5] 1.5\n\
         [(1, 'one')]\n\
         ['a', 'b']\n\
         {'x': 'ex', 'y': 'why'} ex\n\
         {'t'}\n\
         ['a', 'b']\n\
         ['x', 'y']\n\
         ['a']\n\
         ['a']\n"
    );
    // A tuple a loop unpacks types its targets for the list they fill.
    assert_eq!(
        call_str(
            "def f() -> str:\n\
             \x20   pairs = [(\"a\", 1), (\"b\", 2)]\n\
             \x20   out = []\n\
             \x20   for k, v in pairs:\n\
             \x20       out.append(k)\n\
             \x20   return out[1]\n",
            "f"
        ),
        "b"
    );
    // A loop over a method's result, or over standard input, whose element
    // the body works on before storing it.
    let run = run_main(
        &dedent(
            r#"
            import sys


            def main() -> None:
                words = []
                for w in "a b".split():
                    words.append(w)
                print(words)
                got = []
                for line in sys.stdin:
                    got.append(line.strip())
                print(got)
                seen = {}
                for w2 in words:
                    seen[w2] = len(w2)
                print(seen)


            if __name__ == "__main__":
                main()
            "#,
        ),
        "x\ny\n",
        &[],
    );
    assert_eq!(run.stdout, "['a', 'b']\n['x', 'y']\n{'a': 1, 'b': 1}\n");
}

/// A dict comprehension appended every entry, so a repeated key was held
/// twice (`{x % 2: x for x in range(4)}` was `{0: 0, 1: 1, 0: 2, 1: 3}`); it
/// now inserts as `d[k] = v` does, the first position kept and the last
/// value. A comprehension element that is a call answering None built an
/// invalid module. Every line is CPython's output for the same source.
#[test]
fn a_dict_comprehension_keeps_one_entry_per_key() {
    let run = run_main(
        &dedent(
            r#"
            def main() -> None:
                parity = {x % 2: x for x in range(4)}
                print(parity, len(parity))
                words = ["apple", "avocado", "banana"]
                first = {w[0]: w for w in words}
                print(first, len(first), first["a"])
                halves = {x // 1.0: x for x in [1.5, 1.75, 2.5]}
                print(halves)
                ages = {"ann": 30, "bob": 25, "cy": 30}
                by_age = {v: k for k, v in ages.items()}
                print(by_age)
                grid = {(r, c % 2): r * c for r in range(2) for c in range(3)}
                print(grid)
                big = {i % 50: i for i in range(200)}
                print(len(big), big[0], big[49])
                log: list[int] = []
                print([log.append(v) for v in [3, 1]], log)
                print({v: log.clear() for v in [3, 1]}, log)


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "{0: 2, 1: 3} 2\n\
         {'a': 'avocado', 'b': 'banana'} 2 avocado\n\
         {1.0: 1.75, 2.0: 2.5}\n\
         {30: 'cy', 25: 'bob'}\n\
         {(0, 0): 0, (0, 1): 0, (1, 0): 2, (1, 1): 1}\n\
         50 150 199\n\
         [None, None] [3, 1]\n\
         {3: None, 1: None} []\n"
    );
}

/// A generator expression was built as a list where it was made, so in a
/// `for` over one every element was computed before the body ran, and
/// `any()` / `all()` computed every element (an endless source never ended).
/// A `for` over one is now the expression's own loop, and `any()` / `all()`
/// stop at the element that decides them. Every line is CPython's output.
#[test]
fn a_generator_expression_runs_as_its_loop_and_any_all_stop_early() {
    let run = run_main(
        &dedent(
            r#"
            import itertools


            def f(y: int) -> int:
                print("f", y)
                return y * 10


            def loud(y: int) -> bool:
                print("check", y)
                return y > 1


            def main() -> None:
                ys = [1, 2, 3]
                for x in (f(y) for y in ys):
                    print("body", x)
                for x2 in (f(y) for y in ys if y != 2):
                    if x2 > 20:
                        break
                    print("body2", x2)
                else:
                    print("no break")
                for x3 in (y * 2 for y in ys):
                    if x3 == 4:
                        continue
                    print("body3", x3)
                else:
                    print("ran out")
                d = {"a": 1, "b": 2}
                for k, v in ((k, v * 100) for k, v in d.items()):
                    print(k, v)
                print(any(loud(y) for y in ys))
                print(all(loud(y) for y in ys))
                print(any(n > 3 for n in itertools.count()))
                print(all(y > 0 for y in ys), any(y > 9 for y in ys), all(y > 9 for y in []))
                print(sum(y * y for y in ys), sorted(-y for y in ys))
                print(any([loud(y) for y in ys]))
                words = ["a", "bb"]
                print(any(len(w) > 1 for w in words if w != "zz"))


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "f 1\n\
         body 10\n\
         f 2\n\
         body 20\n\
         f 3\n\
         body 30\n\
         f 1\n\
         body2 10\n\
         f 3\n\
         body3 2\n\
         body3 6\n\
         ran out\n\
         a 100\n\
         b 200\n\
         check 1\n\
         check 2\n\
         True\n\
         check 1\n\
         False\n\
         True\n\
         True False True\n\
         14 [-3, -2, -1]\n\
         check 1\n\
         check 2\n\
         check 3\n\
         True\n\
         True\n"
    );
}

/// `Counter()` of a generator whose element was a method call, or of any
/// comprehension, was refused before its variables were typed, and
/// `self.f[k] += v` on a `Counter` field was refused where a local took it.
/// Every line is CPython's output.
#[test]
fn counters_from_generators_and_in_fields() {
    let run = run_main(
        &dedent(
            r#"
            from collections import Counter


            class T:
                def __init__(self) -> None:
                    self.f: Counter[str] = Counter()
                    self.n = 0


            def main() -> None:
                names = ["ann", "bob", "Ann"]
                c = Counter(n.upper() for n in names)
                print(c, c["ANN"])
                lengths = Counter(len(n) for n in names if n != "bob")
                print(lengths)
                t = T()
                t.f["a"] += 2
                t.f["a"] += 1
                t.f["b"] -= 1
                print(t.f, t.f["a"])


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "Counter({'ANN': 2, 'BOB': 1}) 2\n\
         Counter({3: 2})\n\
         Counter({'a': 3, 'b': -1}) 3\n"
    );
}

/// The `str` methods added in IR and in the case tables (`removeprefix`,
/// `removesuffix`, `rfind`, `rindex`, `partition`, `rpartition`, `zfill`,
/// `expandtabs`, `splitlines`, `rsplit`, `replace` with a count, `swapcase`,
/// `istitle`, `isascii`), and `replace` on a literal receiver, which was
/// folded to replace only the first occurrence (`"aaaa".replace("a", "b")`
/// was `baaa`). Every line is CPython's output for the same source.
#[test]
fn str_methods_answer_as_cpython_does() {
    let run = run_main(
        &dedent(
            r#"
            def show(s: str) -> None:
                print(repr(s.swapcase()), s.istitle(), s.isascii())


            def main() -> None:
                for s in ["Hello World", "hELLO wORLD", "ΣΑΣ", "ὈΔΥΣΣΕΎΣ", "ß", "ǅungla", "Ǆ", "", "abc123", "éclair", "Title Case Here", "Not title", "  Leading", "ΣΑΣ ΣΑΣ", "123"]:
                    show(s)
                print("ǅ".istitle(), "Ǆ".istitle(), "A".istitle(), "a".istitle(), "Aa Bb".istitle(), "AA".istitle())


            def main2() -> None:
                s = "Hello, World"
                print(s.removeprefix("Hello"), s.removeprefix("x"), s.removesuffix("World"), s.removesuffix(""), "é-x".removeprefix("é"))
                print(s.rfind("o"), s.rfind("zz"), s.rfind(""), "ééé".rfind("é"), s.rindex("l"))
                try:
                    s.rindex("q")
                except ValueError as e:
                    print("ValueError:", e)
                print(s.partition(", "), s.partition("x"), s.rpartition("o"), s.rpartition("x"))
                try:
                    s.partition("")
                except ValueError as e:
                    print("ValueError:", e)
                print("42".zfill(5), "-42".zfill(5), "+7".zfill(4), "abc".zfill(2), "".zfill(3), "é".zfill(3))
                print(repr("a\tb\tc".expandtabs()), repr("ab\tc".expandtabs(4)), repr("x\ty\nz\tw".expandtabs(3)), repr("a\tb".expandtabs(0)), repr("a\tb".expandtabs(tabsize=2)))
                text = "one\ntwo\r\nthree\rfour\x0bfive six"
                print(text.splitlines(), text.splitlines(True), "".splitlines(), "x\n".splitlines(keepends=True), "\n\n".splitlines())
                print("a b  c ".rsplit(), "a b  c".rsplit(maxsplit=1), " a b c ".rsplit(None, 1), "a,b,,c".rsplit(","), "a,b,,c".rsplit(",", 2), "abc".rsplit("x"), "a--b--c".rsplit("--", 1))
                try:
                    "a".rsplit("")
                except ValueError as e:
                    print("ValueError:", e)
                print("aaaa".replace("a", "b", 2), "aaaa".replace("a", "b", 0), "aaaa".replace("a", "b", -1), "abc".replace("", "-", 2), "abc".replace("", "-", 9), "x.y.z".replace(".", "::", 1), "aaa".replace("a", "b", count=1))
                words = ["ab", "cd"]
                print([w.zfill(4) for w in words], "-".join(w.removeprefix("a") for w in words))


            if __name__ == "__main__":
                main()
                main2()
                print("aaaa".replace("a", "b"), "a.b.c".replace(".", "-"), "aaa".replace("a", "b", 1))
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(
        run.stdout,
        "'hELLO wORLD' True True\n\
         'Hello World' False True\n\
         'σας' False False\n\
         'ὀδυσσεύς' False False\n\
         'SS' False False\n\
         'ǅUNGLA' True False\n\
         'ǆ' True False\n\
         '' False True\n\
         'ABC123' False True\n\
         'ÉCLAIR' False False\n\
         'tITLE cASE hERE' True True\n\
         'nOT TITLE' False True\n\
         '  lEADING' True True\n\
         'σας σας' False False\n\
         '123' False True\n\
         True True True False True False\n\
         , World Hello, World Hello,  Hello, World -x\n\
         8 -1 12 2 10\n\
         ValueError: substring not found\n\
         ('Hello', ', ', 'World') ('Hello, World', '', '') ('Hello, W', 'o', 'rld') ('', '', 'Hello, World')\n\
         ValueError: empty separator\n\
         00042 -0042 +007 abc 000 00é\n\
         'a       b       c' 'ab  c' 'x  y\\nz  w' 'ab' 'a b'\n\
         ['one', 'two', 'three', 'four', 'five', 'six'] ['one\\n', 'two\\r\\n', 'three\\r', 'four\\x0b', 'five\\u2028', 'six'] [] ['x\\n'] ['', '']\n\
         ['a', 'b', 'c'] ['a b', 'c'] [' a b', 'c'] ['a', 'b', '', 'c'] ['a,b', '', 'c'] ['abc'] ['a--b', 'c']\n\
         ValueError: empty separator\n\
         bbaa aaaa bbbb -a-bc -a-b-c- x::y.z baa\n\
         ['00ab', '00cd'] b-cd\n\
         bbbb a-b-c baa\n"
    );
}

/// A `finally` run while an exception is in flight ran only up to its first
/// call: the call's check after it took the exception for one the call had
/// raised and unwound, so the rest of the `finally` was skipped. And tuple
/// unpacking into a str variable that already held one left the variable's
/// length where it was, so `best, n = key, 1` after `best = ""` read back as
/// the empty string.
#[test]
fn finally_runs_whole_and_unpacking_keeps_str_lengths() {
    let run = run_main(
        &dedent(
            r#"
            def finally_calls() -> None:
                try:
                    try:
                        raise ValueError("x")
                    finally:
                        print("a")
                        print("b".upper())
                        print("c")
                except ValueError as e:
                    print("caught", e)


            def unpack_into_str() -> None:
                best = ""
                top = -1
                for k in ["ada", "bo", "cyd"]:
                    if len(k) > top:
                        best, top = k, len(k)
                print(f"[{best}] {top}")


            if __name__ == "__main__":
                finally_calls()
                unpack_into_str()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stdout, "a\nB\nc\ncaught x\n[ada] 3\n");
}

/// A `finally` runs when a handler of its `try` raises, a bare `raise` or a
/// new exception, before the exception goes on: in a function, caught by an
/// outer `try` of the same function, nested in a handler, in a loop, in a
/// generator, and in a coroutine. The handlers ran outside the `try`'s
/// region, so the exception went straight to the enclosing `try` and the
/// `finally` was skipped.
#[test]
fn finally_runs_when_a_handler_raises() {
    let run = run_main(
        &dedent(
            r#"
            import asyncio


            def convert(n: int) -> int:
                try:
                    if n < 0:
                        raise ValueError("negative")
                    return n * 2
                except ValueError as e:
                    print("converting", e)
                    raise KeyError("bad " + str(n))
                finally:
                    print("finally", n)


            def same_function() -> str:
                log = []
                try:
                    try:
                        raise ValueError("inner")
                    except ValueError:
                        log.append("handler")
                        raise
                    finally:
                        log.append("finally")
                except ValueError as e:
                    log.append("outer " + str(e))
                return ",".join(log)


            def nested() -> None:
                try:
                    raise IndexError("a")
                except IndexError:
                    try:
                        raise TypeError("b")
                    except TypeError:
                        print("inner handler")
                        raise
                    finally:
                        print("inner finally")
                finally:
                    print("outer finally")


            def looped() -> int:
                total = 0
                for i in range(3):
                    try:
                        try:
                            if i == 1:
                                raise ValueError("one")
                            total += i
                        except ValueError:
                            raise RuntimeError("wrapped")
                        finally:
                            total += 10
                    except RuntimeError as e:
                        print("caught", e, total)
                return total


            def gen():
                try:
                    yield 1
                    raise ValueError("in gen")
                except ValueError:
                    print("gen handler")
                    raise
                finally:
                    print("gen finally")


            async def coro() -> None:
                try:
                    await asyncio.sleep(0)
                    raise ValueError("in coro")
                except ValueError:
                    print("coro handler")
                    raise
                finally:
                    print("coro finally")


            async def main() -> None:
                try:
                    await coro()
                except ValueError as e:
                    print("main caught", e)


            if __name__ == "__main__":
                print(convert(3))
                try:
                    convert(-1)
                except KeyError as e:
                    print("caught", e)
                print(same_function())
                try:
                    nested()
                except TypeError as e:
                    print("nested caught", e)
                print(looped())
                try:
                    for v in gen():
                        print("got", v)
                except ValueError as e:
                    print("gen caught", e)
                asyncio.run(main())
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(run.stdout, "finally 3\n6\nconverting negative\nfinally -1\ncaught 'bad -1'\nhandler,finally,outer inner\ninner handler\ninner finally\nouter finally\nnested caught b\ncaught wrapped 20\n32\ngot 1\ngen handler\ngen finally\ngen caught in gen\ncoro handler\ncoro finally\nmain caught in coro\n");
}

/// A walk over bytes yields its ints, as CPython's does: `list(b)`,
/// `tuple(b)`, a comprehension over bytes, `sum()`, and `max()` read the
/// bytes' (offset, length) pair as a list header and walked whatever memory
/// followed, so `list(b"hi!")` printed thousands of stray words.
#[test]
fn walking_bytes_yields_its_ints() {
    let run = run_main(
        &dedent(
            r#"
            def total(b: bytes) -> int:
                return sum([x for x in b])


            def main() -> None:
                b = b"hi!"
                print(list(b), tuple(b), [x * 2 for x in b if x > 100])
                xs: list[int] = list(bytes([1, 2]))
                print(xs, total(b), max(b), sum(b), list(b""), {x: x % 7 for x in b})


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "[104, 105, 33] (104, 105, 33) [208, 210]\n[1, 2] 242 105 242 [] {104: 6, 105: 0, 33: 5}\n"
    );
}

/// `a or b` and `a and b` answer one of their operands, as CPython's do: `0 or
/// 7` is 7, `xs or ys` a list, `name or "anon"` a str when `name` is an
/// `Optional[str]`, and `c and x or y` the older spelling of `x if c else y`.
/// Each answered its operands' truth, so `0 or 7` printed True and
/// `xs or [1, 2]` printed True, and a str or float operand failed validation.
#[test]
fn and_or_answer_an_operand() {
    let run = run_main(
        &dedent(
            r#"
            from typing import Optional


            class Shape:
                def area(self) -> int:
                    return 0

                def __bool__(self) -> bool:
                    return self.area() > 0


            class Square(Shape):
                def __init__(self, n: int) -> None:
                    self.n = n

                def area(self) -> int:
                    return self.n * self.n


            def greet(name: Optional[str]) -> str:
                return "hi " + (name or "anon")


            def first(xs: list[int], ys: list[int]) -> list[int]:
                return xs or ys


            def count(d: dict[str, int], k: str) -> int:
                return d.get(k) or 0


            def pick(a: Shape, b: Shape) -> Shape:
                return a or b


            def fact(n: int) -> int:
                return n <= 1 and 1 or n * fact(n - 1)


            def chain(a: str, b: str, c: str) -> str:
                return a or b or c


            def both(a: str, b: str) -> str:
                return a and b


            def scale(x: float, y: float) -> float:
                return x or y


            def maybe(n: int) -> Optional[int]:
                return n or None


            def main() -> None:
                print(greet(None), greet(""), greet("bob"))
                print(first([], [1, 2]), first([3], [4]))
                d = {"a": 2, "z": 0}
                print(count(d, "a"), count(d, "b"), count(d, "z"))
                print(pick(Square(0), Square(3)).area(), pick(Square(2), Square(5)).area())
                print(fact(5), fact(1))
                print(chain("", "", "c"), chain("", "b", "c"), chain("a", "b", "c"))
                print(repr(both("", "x")), both("y", "x"))
                print(scale(0.0, 2.5), scale(1.5, 2.5))
                print(maybe(0), maybe(4))
                print(not ("" or 0), not ("a" or 0), bool("" or ""), bool([] or [1]))
                words = ["", "a", "", "b"]
                print([w or "-" for w in words])
                total = 0
                for i in range(5):
                    total += i and 10 or 1
                print(total)
                s = ""
                n = 0
                while (s or "x") != "done" and n < 3:
                    n += 1
                    s = n == 3 and "done" or ""
                print(n, s)
                print(f"{'' or 'empty'} {3 and 4}")
                x = 0
                y = x or 5 if True else 9
                print(y)


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(run.stdout, "hi anon hi anon hi bob\n[1, 2] [3]\n2 0 0\n9 4\n120 1\nc b a\n'' x\n2.5 1.5\nNone 4\nTrue False False True\n['-', 'a', '-', 'b']\n41\n3 done\nempty 4\n5\n");
}

/// In a condition, `and` and `or` test each operand for truth. A str operand
/// left its offset on the stack, so `if s and t:` failed validation, and a list
/// operand was its pointer, so `[] or []` was true.
#[test]
fn and_or_test_str_and_list_operands_for_truth() {
    let run = run_main(
        &dedent(
            r#"
            def check(s: str, t: str) -> str:
                if s and t:
                    return "both"
                if s or t:
                    return "one"
                return "none"


            def main() -> None:
                print(check("", ""), check("a", ""), check("", "b"), check("a", "b"))
                a: list[int] = []
                b: list[int] = []
                print("t" if a or b else "f", "t" if a or [1] else "f")
                print(not ("" or 0), not ("a" or 0), bool("" or ""), bool([] or [1]))
                n = 3
                name = ""
                if n > 0 or name:
                    print("mixed operands only need their truth")
                while name or n:
                    n -= 1
                print(n)


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "none one one both\nf t\nTrue False False True\nmixed operands only need their truth\n0\n"
    );
}

/// `and` / `or` whose operands share no type are refused where the answer is
/// used as a value: it is one of the operands, and one place cannot hold both
/// (`n or "none"` is an int or a str, `n > 1 and n` a bool or an int). Where
/// only its truth is used they need none.
#[test]
fn and_or_of_operands_with_no_shared_type_are_refused() {
    for (body, op, types) in [
        ("n = 3\n    print(n or \"none\")", "or", "(int and str)"),
        ("s = \"a\"\n    print(s and 5)", "and", "(str and int)"),
        ("n = 0\n    print(n > 1 and n)", "and", "(bool and int)"),
    ] {
        let src = format!("def main() -> None:\n    {body}\n");
        let err = try_compile(&src).expect_err("operands with no shared type must be refused");
        assert!(
            err.contains(&format!(
                "operands of this `{op}` have different types {types}"
            )),
            "{err}"
        );
    }
    let truth = "def main() -> None:\n    n = 3\n    if n > 1 and \"a\":\n        print(n)\n";
    assert!(try_compile(truth).is_ok());
}

/// What a bytearray does not implement is refused, never answered wrong: it
/// is unhashable as in CPython (a set member or a dict key), `decode()` is
/// not supported (as it is not for bytes), and `bytearray(s, encoding)` needs
/// `str.encode()`.
#[test]
fn bytearray_refuses_what_it_does_not_implement() {
    for (body, needle) in [
        (
            "s = {bytearray(b\"a\")}\n    print(s)",
            "unhashable type: 'bytearray' cannot be a set member",
        ),
        (
            "d = {bytearray(b\"a\"): 1}\n    print(d)",
            "unhashable type: 'bytearray' cannot be a dict key",
        ),
        (
            "print(bytearray(b\"a\").decode())",
            "'bytearray' object has no attribute 'decode'",
        ),
        (
            "print(bytearray(\"abc\", \"utf-8\"))",
            "bytearray() of a str and its encoding is not supported",
        ),
    ] {
        let src = format!("def main() -> None:\n    {body}\n");
        let err = try_compile(&src).expect_err("this must be refused");
        assert!(err.contains(needle), "expected `{needle}` in: {err}");
    }
}

/// A base that is no class was left out of the class, which then had nothing
/// its base gives: `class Stack(list)` answered False to
/// `isinstance(s, list)`, `class C(Unknown)` compiled where CPython raises
/// `NameError`, and `class C(make_base())` lost the class the call answers.
/// Each is refused.
#[test]
fn a_base_that_is_not_a_class_is_refused() {
    for (source, needle) in [
        (
            "class Stack(list):\n    pass\n\ndef main() -> None:\n    print(isinstance(Stack(), list))\n",
            "subclasses the builtin 'list'",
        ),
        (
            "class D(dict):\n    pass\n\ndef main() -> None:\n    print(isinstance(D(), dict))\n",
            "subclasses the builtin 'dict'",
        ),
        (
            "class C(Unknown):\n    pass\n\ndef main() -> None:\n    print(C())\n",
            "names the base 'Unknown', which is not a class",
        ),
        (
            "class A:\n    pass\n\ndef make_base() -> type[A]:\n    return A\n\n\
             class C(make_base()):\n    pass\n\ndef main() -> None:\n    print(isinstance(C(), A))\n",
            "has a base that is not a class name",
        ),
        (
            "from typing import List\n\nclass Stack(List[int]):\n    pass\n\n\
             def main() -> None:\n    print(isinstance(Stack(), list))\n",
            "has the subscripted base 'List[...]'",
        ),
    ] {
        let err = try_compile(source).expect_err("a base that is not a class must be refused");
        assert!(err.contains(needle), "expected `{needle}` in: {err}");
    }
}

/// The bases that are classes, and the markers that add nothing an instance
/// has, still compile: a class of the program, `object`, `abc.ABC`, a builtin
/// exception, and a standard-library class.
#[test]
fn bases_that_are_classes_still_compile() {
    let run = run_main(
        &dedent(
            r#"
            import abc
            import logging
            from abc import ABC


            class Base(object):
                def name(self) -> str:
                    return "base"


            class Shape(ABC):
                def sides(self) -> int:
                    return 0


            class Square(Shape, Base):
                def sides(self) -> int:
                    return 4


            class Marked(abc.ABC):
                pass


            class Broken(ValueError):
                pass


            class Quiet(logging.Handler):
                def emit(self, record: logging.LogRecord) -> None:
                    pass


            if __name__ == "__main__":
                s = Square()
                print(s.sides(), s.name(), isinstance(s, Base), isinstance(Marked(), Marked))
                try:
                    raise Broken("bad")
                except ValueError as e:
                    print(type(e).__name__, e)
                print(isinstance(Quiet(), logging.Handler))
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(run.stdout, "4 base True True\nBroken bad\nTrue\n");
}

/// `list.sort()` of strs, bytes, and tuples of them and numbers sorts in
/// place, in CPython's order (strs by code point, tuples member by member),
/// through every name for the list. It was refused, where `sorted()` took
/// the same list.
#[test]
fn list_sort_orders_strs_bytes_and_tuples_in_place() {
    let run = run_main(
        &dedent(
            r#"
            from typing import List, Tuple


            def main() -> None:
                words = ["pear", "Apple", "fig", "apple", "", "éclair", "fig"]
                words.sort()
                print(words)
                words.sort(reverse=True)
                print(words)
                pairs: List[Tuple[int, str]] = [(2, "b"), (1, "z"), (2, "a"), (1, "a")]
                pairs.sort()
                print(pairs)
                pairs.sort(reverse=True)
                print(pairs)
                chunks = [b"b", b"abc", b"", b"ab"]
                chunks.sort()
                print(chunks)
                alias = words
                alias.sort()
                print(words is alias, words[0] == "", len(words))
                empty: List[str] = []
                empty.sort()
                one = ["x"]
                one.sort()
                print(empty, one)


            if __name__ == "__main__":
                main()
            "#,
        ),
        "",
        &[],
    );
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "['', 'Apple', 'apple', 'fig', 'fig', 'pear', 'éclair']\n\
         ['éclair', 'pear', 'fig', 'fig', 'apple', 'Apple', '']\n\
         [(1, 'a'), (1, 'z'), (2, 'a'), (2, 'b')]\n\
         [(2, 'b'), (2, 'a'), (1, 'z'), (1, 'a')]\n\
         [b'', b'ab', b'abc', b'b']\n\
         True True 7\n\
         [] ['x']\n"
    );
}

/// `list.sort()` of instances stays refused: ordering them calls the
/// program's `__lt__`, which `sorted()` does and the in-place sort does not.
#[test]
fn list_sort_of_instances_is_still_refused() {
    let source = "class P:\n    def __init__(self, n: int) -> None:\n        self.n = n\n\n    \
                  def __lt__(self, other: \"P\") -> bool:\n        return self.n < other.n\n\n\
                  def main() -> None:\n    ps = [P(2), P(1)]\n    ps.sort()\n    print(ps[0].n)\n";
    let err = try_compile(source).expect_err("sorting instances in place must be refused");
    assert!(
        err.contains("list.sort() does not support elements of type"),
        "{err}"
    );
}

/// A repeat count past what an int holds (`a{2147483648}`) wrapped to a
/// negative one, which every subject satisfied: the pattern matched where
/// CPython's cannot.
#[test]
fn a_repeat_count_past_an_int_does_not_wrap() {
    let src = dedent(
        r#"
        import re

        def f() -> int:
            hits = 0
            if re.search("a{2147483648}", "aaa") is not None:
                hits += 1
            if re.search("a{1,2147483648}", "aaa") is not None:
                hits += 10
            if re.search("(?:a{4294967294})?b", "aab") is not None:
                hits += 100
            return hits
        "#,
    );
    assert_eq!(call_i32(&src, "f"), 110);
}

/// A parameter named as a module constant was read as the constant where it
/// was a pattern: `re.search(PATTERN, s)` compiled the constant's text in
/// place of what the function was given.
#[test]
fn a_parameter_named_as_a_pattern_constant_is_the_parameter() {
    let src = dedent(
        r#"
        import re

        PATTERN = "a+"
        WORD = re.compile("x")

        def has(PATTERN: str, text: str) -> bool:
            return re.search(PATTERN, text) is not None

        def held(WORD: str, text: str) -> bool:
            return re.search(WORD, text) is not None

        def f() -> int:
            hits = 0
            if has("b", "bbb"):
                hits += 1
            if has("b", "aaa"):
                hits += 10
            if held("b", "bbb"):
                hits += 100
            if re.search(PATTERN, "caat") is not None:
                hits += 1000
            return hits
        "#,
    );
    assert_eq!(call_i32(&src, "f"), 1101);
}

/// A module variable two files define: merged modules share one namespace,
/// so both files read one of the two, and `NAME = "mod"` in one file and
/// `NAME = "main"` in the other printed "mod" from both. It is an error now,
/// as a function defined twice is. The same constant in both files is one
/// constant.
#[test]
fn a_module_variable_two_files_define_is_refused() {
    let module = "NAME = \"mod\"\n\ndef who() -> str:\n    return NAME\n";
    let main =
        "from mod import who\n\nNAME = \"main\"\n\ndef both() -> str:\n    return who() + NAME\n";
    let err = try_compile_multi(&[("mod.py", module), ("main.py", main)])
        .expect_err("two files defining NAME");
    assert!(
        err.contains("duplicate variable 'NAME' in main.py"),
        "{err}"
    );

    // A list each file builds is two lists in CPython, so it is refused too.
    let module = "items = [1, 2]\n\ndef first() -> int:\n    return items[0]\n";
    let main = "from mod import first\n\nitems = [7]\n\ndef both() -> int:\n    return first() + items[0]\n";
    let err = try_compile_multi(&[("mod.py", module), ("main.py", main)])
        .expect_err("two files defining items");
    assert!(err.contains("duplicate variable 'items'"), "{err}");

    // The same constant in both is read alike by both.
    let module = "LIMIT = 3\n\ndef limit() -> int:\n    return LIMIT\n";
    let main = "from mod import limit\n\nLIMIT = 3\n\ndef both() -> int:\n    return limit() * 10 + LIMIT\n";
    let wasm = try_compile_multi(&[("mod.py", module), ("main.py", main)])
        .expect("the same constant in two files");
    let (instance, mut store) = harness::instantiate_wasm(&wasm);
    assert_eq!(
        harness::call_instance_i32(&instance, &mut store, "both"),
        33
    );

    // Unless a function rebinds it: each module has its own in CPython.
    let module =
        "COUNT = 0\n\ndef bump() -> int:\n    global COUNT\n    COUNT += 1\n    return COUNT\n";
    let main =
        "from mod import bump\n\nCOUNT = 0\n\ndef both() -> int:\n    return bump() + COUNT\n";
    let err = try_compile_multi(&[("mod.py", module), ("main.py", main)])
        .expect_err("a constant one file rebinds");
    assert!(err.contains("duplicate variable 'COUNT'"), "{err}");
}

/// A class two files define: both were kept under one name, and which
/// one a call made depended on the order the files were merged in.
#[test]
fn a_class_two_files_define_is_refused() {
    let module = "class Point:\n    def show(self) -> str:\n        return \"mod\"\n\ndef make() -> str:\n    return Point().show()\n";
    let main = "from mod import make\n\nclass Point:\n    def show(self) -> str:\n        return \"main\"\n\ndef both() -> str:\n    return make() + Point().show()\n";
    let err = try_compile_multi(&[("mod.py", module), ("main.py", main)])
        .expect_err("two files defining Point");
    assert!(err.contains("duplicate class 'Point' in main.py"), "{err}");
}

/// An instance given where an optional collection is declared was read as the
/// collection: `f(P(3))` for `xs: Optional[list[int]]` printed `[0]`, and an
/// `Optional[P]` given where an int or a list is declared printed an address.
/// Only the plain types were checked.
#[test]
fn an_instance_is_not_read_as_an_optional_collection() {
    let class = "from typing import Optional\n\nclass P:\n    def __init__(self, n: int):\n        self.n = n\n\n";
    for (slot, given) in [
        ("Optional[list[int]]", "P"),
        ("Optional[dict[str, int]]", "Optional[P]"),
        ("Optional[str]", "P"),
        ("list[int]", "Optional[P]"),
        ("int", "Optional[P]"),
    ] {
        let src = format!(
            "{class}def f(x: {slot}) -> None:\n    print(x)\n\ndef g(p: {given}) -> None:\n    f(p)\n"
        );
        let err = harness::try_compile(&src).expect_err("an instance where a value is declared");
        assert!(
            err.contains("an instance of P is used where"),
            "{slot} given {given}: {err}"
        );
    }
}

/// `Stack(shared)`, of an instance a module variable holds, took the instance
/// for a list and printed what its block held.
#[test]
fn a_user_list_is_made_from_one_a_module_variable_holds() {
    let src = dedent(
        r#"
        from collections import UserDict, UserList


        class Stack(UserList[int]):
            pass


        class Upper(UserDict[str, int]):
            pass


        shared = Stack([3, 1])
        table = Upper({"a": 1})


        def copied() -> Stack:
            return Stack(shared)


        print(Stack(shared), copied(), Upper(table), Upper(table, b=2))
        table.update(c=3)
        print(table)
        "#,
    );
    let run = run_main(&src, "", &[]);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        "[3, 1] [3, 1] {'a': 1} {'a': 1, 'b': 2}\n{'a': 1, 'c': 3}\n"
    );
}

// ---------------------------------------------------------------------------
// Comprehensions and method arguments
// ---------------------------------------------------------------------------

/// A comprehension's filter, and the element `any()` and `all()` decide on,
/// were emitted as values and branched on as they were: a float left an f64
/// where a bool goes and the module failed to validate, a str did the same
/// with its pair, and a list or an instance tested its pointer, which is never
/// zero, so `[g for g in groups if g]` kept the empty lists and
/// `any(g for g in [[], []])` was True. They are tested for truth now, as an
/// `if` statement tests them.
#[test]
fn a_comprehension_filter_tests_its_value_for_truth() {
    let src = dedent(
        r#"
        class Box:
            def __init__(self, n: int):
                self.n = n

            def __len__(self) -> int:
                return self.n


        def main():
            fines = [3.0, 0.0, 1.5]
            print([f for f in fines if f])
            words = ["a", "", "bc", ""]
            print([w for w in words if w], {w for w in words if w} == {"a", "bc"})
            groups = [[1], [], [2, 3], []]
            print(len([g for g in groups if g]), {len(g): g for g in groups if g})
            boxes = [Box(0), Box(2), Box(1)]
            print([b.n for b in boxes if b])
            print(any(g for g in [[], []]), all(g for g in [[1], []]), any(g for g in [[], [0]]))
            print(any(w for w in ["", ""]), all(w for w in ["x", ""]), all(w for w in ["x", "y"]))
            print(any(f for f in [0.0, 0.0]), all(f for f in [1.5, 0.0]), any(f for f in [0.0, -2.5]))


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "[3.0, 1.5]\n['a', 'bc'] True\n2 {1: [1], 2: [2, 3]}\n[2, 1]\nFalse False True\nFalse False True\nFalse False True\n"
    );
}

/// `{k: v for k, v in d.items()}` over floats: every unpacked member was
/// read as an i32 word into the f64 local made for it, and the module failed
/// to validate. A float member is read as the whole slot it is, as the `for`
/// statement reads it, and a name bound twice (`_, x, _`) keeps its last
/// value.
#[test]
fn a_comprehension_unpacks_a_float_member_at_its_width() {
    let src = dedent(
        r#"
        def main():
            env = {"x": 2.5, "y": -1.25}
            print({k: v * 2 for k, v in env.items()})
            print([v for k, v in env.items()], [round(v, 1) for _, v in env.items() if v > 0])
            pairs = [(1.5, 2), (0.5, 4)]
            print(sum(p * q for p, q in pairs), [q for p, q in pairs if p])
            points = [("a", 1.0, 2.0), ("b", 3.5, -0.5)]
            print([f"{name}:{x + y:.2f}" for name, x, y in points])
            print(max(x for _, x, _ in points), any(y < 0 for _, _, y in points))
            print([last for last, _, last in [(1.0, "s", 2.0)]])
            nested = [[(1.0, 2.0)], [(3.0, 4.0), (5.0, 6.0)]]
            print([a * b for row in nested for a, b in row])


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "{'x': 5.0, 'y': -2.5}\n[2.5, -1.25] [2.5]\n5.0 [2, 4]\n['a:3.00', 'b:3.00']\n3.5 True\n[2.0]\n[2.0, 12.0, 30.0]\n"
    );
}

/// `{p for p, n in counts.items()}` with tuple keys: a target unpacked from
/// a tuple was typed only when it was a str, float, or instance, so a tuple
/// member was an untyped word, hashed by its address where `in` hashes a
/// tuple by value. The set could not find its own elements, and a Game of
/// Life step answered an empty board.
#[test]
fn a_set_or_dict_comprehension_keyed_by_an_unpacked_tuple_finds_its_keys() {
    let src = dedent(
        r#"
        from itertools import product


        def life_step(alive: set[tuple[int, int]]) -> set[tuple[int, int]]:
            counts: dict[tuple[int, int], int] = {}
            for r, c in alive:
                for dr, dc in product((-1, 0, 1), repeat=2):
                    if dr or dc:
                        key = (r + dr, c + dc)
                        counts[key] = counts.get(key, 0) + 1
            return {p for p, n in counts.items() if n == 3 or (n == 2 and p in alive)}


        def main():
            pairs: list[tuple[tuple[int, int], int]] = [((0, 1), 3), ((2, 2), 4)]
            s = {p for p, n in pairs}
            print((0, 1) in s, (2, 2) in s, (1, 0) in s, len(s))
            print([p in s for p in s])
            d = {p: n for p, n in pairs}
            print((0, 1) in d, d.get((2, 2), -1), d[(0, 1)])
            rows: list[tuple[str, int, int]] = [("a", 1, 2), ("b", 3, 4)]
            named = {name: (x, y) for name, x, y in rows}
            print(named, {v: k for k, v in named.items()}[(3, 4)])
            blinker = {(1, 0), (1, 1), (1, 2)}
            once = life_step(blinker)
            print(sorted(once), life_step(once) == blinker)


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "True True False 2\n[True, True]\nTrue 4 3\n{'a': (1, 2), 'b': (3, 4)} b\n[(0, 1), (1, 1), (2, 1)] True\n"
    );
}

/// `m.group(m.lastindex)`: no variant of `group` took an `Optional[int]`, so
/// the call fell to the method that takes no argument with one on the stack,
/// which trapped or failed to validate. None is no group, CPython's
/// `IndexError`.
#[test]
fn match_group_of_an_optional_int_is_the_group_or_index_error() {
    let src = dedent(
        r#"
        import re
        from typing import Optional


        def first(text: str) -> str:
            m = re.match(r"(\d+)|([a-z]+)", text)
            if not m:
                return "-"
            return str(m.group(m.lastindex)) + "/" + str(m[m.lastindex])


        def main():
            print(first("42"), first("ab"), first("!"))
            m = re.match(r"x", "x")
            if m:
                n: Optional[int] = m.lastindex
                try:
                    print(m.group(n))
                except IndexError as e:
                    print("IndexError:", e)
                try:
                    print(m[n])
                except IndexError as e:
                    print("IndexError:", e)


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "42/42 ab/ab -\nIndexError: no such group\nIndexError: no such group\n"
    );
}

/// A method called with more positional arguments than it takes pushed the
/// extra one onto the stack, and the module failed to validate. CPython raises
/// `TypeError`, so it is refused, as a call of a module function is.
#[test]
fn a_method_given_the_wrong_number_of_arguments_is_refused() {
    let source = r#"
        class A:
            def f(self) -> int:
                return 1

            def g(self, x: int, y: int = 2) -> int:
                return x + y

        def main() -> None:
            print(CALL)
        "#;
    for (call, needle) in [
        (
            "A().f(5)",
            "A.f() takes 1 positional argument but 2 were given",
        ),
        ("A().g()", "A.g() missing 1 required positional argument"),
        (
            "A().g(1, 2, 3)",
            "A.g() takes from 2 to 3 positional arguments but 4 were given",
        ),
    ] {
        refused(&source.replace("CALL", call), needle);
    }
    refused(
        r#"
        import re

        def main() -> None:
            m = re.match("(a)", "a")
            if m:
                print(m.start(1, 2))
        "#,
        "re.Match.start() expected at most 1 argument, got 2",
    );
}

// ---------------------------------------------------------------------------
// Numbers, strs, and refusals in place of crashes
// ---------------------------------------------------------------------------

/// `any(words)` over a list of strs answered the first one's truth: the
/// test of a str parks its length in the scratch local that held the list,
/// so `any(["", "a"])` was False. The list, the position, and the answer are
/// held now.
#[test]
fn any_of_a_list_of_strs_tests_every_element() {
    let src = dedent(
        r#"
        def main():
            words = ["", "a", "bb", "", "ccc"]
            print(any(words), all(words), any(["", "", "b"]), any(["", ""]))
            print(all(["x", "y"]), all(["x", ""]), any(["a", ""]), any([]))
            names: list[str] = ["", ""]
            names.append("z")
            print(any(names), all(names[2:]))


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "True False True False\nTrue False True False\nTrue True\n"
    );
}

/// `2 ** -1` is 0.5 in CPython, which an int result cannot hold, so the
/// integer power trapped. A negative constant exponent makes the power a
/// float, in a local, a field, a return, and a list alike, and `0 ** -1` is
/// CPython's ZeroDivisionError.
#[test]
fn an_int_to_a_negative_constant_power_is_a_float() {
    let src = dedent(
        r#"
        class C:
            def __init__(self):
                self.half = 2 ** -1


        def f() -> float:
            return 4 ** -2


        def main():
            print(2 ** -1, 10 ** -2, (-2) ** -3, True ** -1)
            x = 2 ** -1
            y = 10 ** -2 * 3
            print(x, y, x + 1, f(), C().half)
            vals = [2 ** -1, 4 ** -1]
            print(vals, sum(vals))
            try:
                print(0 ** -1)
            except ZeroDivisionError as e:
                print("ZeroDivisionError:", e)


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "0.5 0.01 -0.125 1.0\n0.5 0.03 1.5 0.0625 0.5\n[0.5, 0.25] 0.75\nZeroDivisionError: 0.0 cannot be raised to a negative power\n"
    );
}

/// `round(1234.5678, -2)` trapped, since only 0 to 22 digits were handled.
/// A negative count rounds to tens, hundreds, and so on, halves to even on
/// the exact value as CPython does (`round(25.0, -1)` is 20.0), keeping the
/// sign of zero.
#[test]
fn round_of_a_float_to_negative_digits() {
    let src = dedent(
        r#"
        def main():
            print(round(1234.5678, -2), round(-1234.5678, -2), round(1250.0, -2), round(1350.0, -2))
            print(round(5.0, -1), round(15.0, -1), round(25.0, -1), round(-5.0, -1), round(-4.0, -1))
            print(round(999.5, -1), round(9995.0, -1), round(123456789.123, -3), round(0.001, -1))
            print(round(1e20, -5), round(4.5e15, -1), round(1e300, -22), round(7.0e10, -10))
            print(round(2.675, 2), round(0.125, 2), round(-3.14159, 3), round(2.5, 0))


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "1200.0 -1200.0 1200.0 1400.0\n0.0 20.0 20.0 -0.0 -0.0\n1000.0 10000.0 123457000.0 0.0\n1e+20 4500000000000000.0 1e+300 70000000000.0\n2.67 0.12 -3.142 2.0\n"
    );
}

/// `head, *tail = "abc"` (and any unpacking of a str or bytes) walked the
/// pair a str is as a collection pointer, and the module failed to validate.
/// A str unpacks as its characters and bytes as their values, starred targets
/// included, with CPython's ValueError for the wrong count.
#[test]
fn unpacking_a_str_or_bytes_binds_its_characters() {
    let src = dedent(
        r#"
        def initials(name: str) -> str:
            first, *rest = name
            return first + str(len(rest))


        def main():
            a, b = "xy"
            print(a, b, len(a))
            x, y, z = "héy"
            print(x, y, z)
            head, *tail = "abc"
            print(head, tail, len(tail))
            *init, last = "wxyz"
            print(init, last)
            p, *mid, q = "pqrs"
            print(p, mid, q)
            i, *j = b"xyz"
            print(i, j)
            word = "ok"
            m, n = word
            print(m + n, initials("Ada"))
            try:
                u, v = "abc"
            except ValueError as e:
                print("ValueError:", e)


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "x y 1\nh é y\na ['b', 'c'] 2\n['w', 'x', 'y'] z\np ['q', 'r'] s\n120 [121, 122]\nok A2\nValueError: too many values to unpack (expected 2)\n"
    );
}

/// A search method on a literal folded with its first argument alone, so a
/// start or end was dropped: `"banana".find("a", 2)` answered 1, where
/// CPython answers 3. A search with bounds is computed with them, on a
/// literal as on a variable; `startswith` and `endswith` with bounds are
/// still refused.
#[test]
fn a_search_on_a_literal_with_a_start_is_not_folded() {
    for (call, needle) in [
        (
            r#""banana".startswith("an", 1)"#,
            "str.startswith() takes exactly one argument",
        ),
        (
            r#""banana".endswith("an", 0, 4)"#,
            "str.endswith() takes exactly one argument",
        ),
    ] {
        refused(&format!("def main() -> None:\n    print({call})\n"), needle);
    }
    // CPython 3.13's answers.
    let src = "def main() -> None:\n    print(\"banana\".find(\"a\", 2), \"banana\".index(\"a\", 2, 4), \
               \"banana\".count(\"a\", 2), \"abcabc\".rfind(\"b\", 0, 3), \"a b c d\".split(\" \", 2))\n\n\
               if __name__ == \"__main__\":\n    main()\n";
    assert_eq!(run_main(src, "", &[]).stdout, "3 3 2 1 ['a', 'b', 'c d']\n");
    // With one argument the fold stands.
    let src =
        "def main() -> None:\n    print(\"banana\".find(\"an\"), \"banana\".count(\"a\"))\n\n\
               if __name__ == \"__main__\":\n    main()\n";
    assert_eq!(run_main(src, "", &[]).stdout, "1 3\n");
}

/// `total += 1` before anything assigns `total` is CPython's
/// UnboundLocalError, a module variable without a `global` declaration
/// included. The compiler panicked.
#[test]
fn augmented_assignment_before_any_assignment_is_refused() {
    refused(
        r#"
        def main() -> None:
            total += 1
            print(total)
        "#,
        "cannot access local variable 'total' where it is not associated with a value",
    );
    refused(
        r#"
        COUNT = 0

        def bump() -> int:
            COUNT += 1
            return COUNT
        "#,
        "cannot access local variable 'COUNT'",
    );
}

/// A comprehension that unpacks each str it walks read the str's text as a
/// tuple's slots and trapped. It is refused, pointing at the `for` statement,
/// which unpacks one.
#[test]
fn a_comprehension_unpacking_strs_is_refused() {
    refused(
        r#"
        def main() -> None:
            print([a + b for a, b in ["xy", "zw"]])
        "#,
        "a comprehension unpacking each str it walks into several targets is not supported",
    );
}

// ---------------------------------------------------------------------------
// Numeric programs: zip, enumerate, sum, swaps, and imports
// ---------------------------------------------------------------------------

/// `zip()` and `enumerate()` were refused anywhere but a `for` statement's
/// iterable, so `sum(x * y for x, y in zip(xs, ys))`, `dict(zip(k, v))`, and
/// a comprehension over `enumerate(names, 1)` were. Where something walks
/// them once they are the tuples they yield, built by indexing the sequences
/// (a slice of one included, `zip(xs, xs[1:])`).
#[test]
fn zip_and_enumerate_where_they_are_walked() {
    let src = dedent(
        r#"
        def dot(xs: list[float], ys: list[float]) -> float:
            return sum(x * y for x, y in zip(xs, ys))


        def main():
            names = ["ann", "bob", "cy"]
            scores = [91.5, 78.0, 85.25]
            ages = [31, 25, 40]
            print({n: s for n, s in zip(names, scores)})
            print([f"{n}:{a}" for n, a in zip(names, ages)])
            print([f"{n}:{a}:{s:.1f}" for n, a, s in zip(names, ages, scores)])
            print(list(zip(names, ages)), sorted(zip(ages, names)), max(zip(scores, names)))
            print(dict(zip(names, ages)), dot(scores, [1.0, 2.0, 0.5]))
            print([i for i, s in enumerate(scores)], [c for i, c in enumerate("abc")])
            print({i: n for i, n in enumerate(names, 1)}, list(enumerate("xy", start=10)))
            print(any(a > 30 for a, n in zip(ages, names)), all(s > 70 for _, s in zip(names, scores)))
            print([a - b for a, b in zip(ages, ages[1:])], list(zip("abc", range(2))))
            totals = {"x": 1, "y": 2}
            print([(k, i) for i, k in enumerate(totals)], list(zip(totals, ["p", "q"])))
            print(sum(i * s for i, s in enumerate(scores)), [round(s, 1) for _, s in zip(names, scores)])


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "{'ann': 91.5, 'bob': 78.0, 'cy': 85.25}\n['ann:31', 'bob:25', 'cy:40']\n['ann:31:91.5', 'bob:25:78.0', 'cy:40:85.2']\n[('ann', 31), ('bob', 25), ('cy', 40)] [(25, 'bob'), (31, 'ann'), (40, 'cy')] (91.5, 'ann')\n{'ann': 31, 'bob': 25, 'cy': 40} 290.125\n[0, 1, 2] ['a', 'b', 'c']\n{1: 'ann', 2: 'bob', 3: 'cy'} [(10, 'x'), (11, 'y')]\nTrue True\n[6, -15] [('a', 0), ('b', 1)]\n[('x', 0), ('y', 1)] [('x', 'p'), ('y', 'q')]\n248.5 [91.5, 78.0, 85.2]\n"
    );
}

/// CPython 3.12+ adds floats with Neumaier's compensated summation, so
/// `sum([0.1] * 10)` is 1.0 and `sum([1e100, 1.0, -1e100])` is 1.0; a plain
/// loop answered 0.9999999999999999 and 0.0. A float start makes an int
/// sum a float, and a range is summed (it was refused).
#[test]
fn sum_adds_floats_as_cpython_does() {
    let src = dedent(
        r#"
        import math


        def main():
            print(sum([0.1] * 10), sum([1e100, 1.0, -1e100]), sum([0.1, 0.2, 0.3]))
            print(sum([1.0, 1e16, -1e16]), sum([-0.0]), sum([-0.0], -0.0), sum([math.inf, 1.0]))
            print(sum([math.inf, -math.inf]), sum([1e308, 1e308]), sum([], 2.5), sum([0.5], 1.25))
            print(sum([1, 2, 3], 0.5), sum((0.1, 0.2)), sum(range(10)), sum(range(10, 0, -3)), sum(range(5), 0.5))
            print(sum(range(0)), sum([True, True, False]), sum([3, -4]), sum(range(-3, 3)))
            xs = [0.1 * i for i in range(1, 30)]
            total = sum(xs)
            print(total, sum(x * x for x in xs), sum(xs) / len(xs))


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "1.0 1.0 0.6\n1.0 0.0 -0.0 inf\nnan inf 2.5 1.75\n6.5 0.30000000000000004 45 22 10.5\n0 2 -1 -3\n43.5 85.55000000000001 1.5\n"
    );
}

/// `total = sum(xs)` over floats stored an f64 in the i32 local the scan
/// had typed for an unknown call, and the module failed to validate, as did
/// `dict(pairs)` of int pairs, which panicked on a helper local the scan named
/// after another type. A method named `sum` no longer hides the builtin from
/// a generator expression inside it, and a nested comprehension and a list
/// concatenation are typed.
#[test]
fn a_float_sum_in_a_local_compiles() {
    let src = dedent(
        r#"
        import math


        def mean(xs: list[float]) -> float:
            return sum(xs) / len(xs)


        def corrcoef(xs: list[float], ys: list[float]) -> float:
            mx, my = mean(xs), mean(ys)
            cov = sum((x - mx) * (y - my) for x, y in zip(xs, ys))
            return cov / math.sqrt(sum((x - mx) ** 2 for x in xs) * sum((y - my) ** 2 for y in ys))


        def main():
            total = sum([0.5, 0.25])
            squares = sum([x * x for x in [1.5, 2.0]])
            pairs = [("a", 1), ("b", 2)]
            print(total, squares, round(corrcoef([1.0, 2.0, 4.0], [3.0, 5.0, 4.0]), 12), dict(pairs))
            rows = [[1.0, 2.0], [3.0, 4.0]]
            cells = [[f"{x:.1f}" for x in r] for r in rows]
            print([len(c) for r in cells for c in r], [r + [0.0] for r in rows][1])


        class Grid:
            def __init__(self, cells: list[float]):
                self.cells = cells

            def sum(self) -> float:
                return sum(c * 2 for c in self.cells)


        if __name__ == "__main__":
            main()
            print(Grid([1.5, 2.5]).sum())
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "0.75 6.25 0.327326835354 {'a': 1, 'b': 2}\n[3, 3, 3, 3] [3.0, 4.0, 0.0]\n8.0\n"
    );
}

/// `a[i], a[j] = a[j], a[i]` was refused. The values are evaluated first,
/// then the targets assigned left to right, as CPython does (`a[i], i = 9, 2`
/// stores at the old `i`).
#[test]
fn tuple_assignment_to_subscripts_and_attributes() {
    let src = dedent(
        r#"
        class Point:
            def __init__(self, x: int, y: int):
                self.x = x
                self.y = y


        def bubble(xs: list[int]) -> list[int]:
            n = len(xs)
            for i in range(n):
                for j in range(n - 1 - i):
                    if xs[j] > xs[j + 1]:
                        xs[j], xs[j + 1] = xs[j + 1], xs[j]
            return xs


        def main():
            a = [1, 2, 3, 4]
            a[0], a[3] = a[3], a[0]
            print(a)
            i = 0
            a[i], i = 9, 2
            print(a, i)
            rows = [[1.0, 2.0], [3.0, 4.0]]
            rows[0], rows[1] = rows[1], rows[0]
            print(rows)
            p = Point(1, 2)
            p.x, p.y = p.y, p.x
            print(p.x, p.y)
            d = {"a": 1}
            d["a"], d["b"] = d.get("b", 0), d["a"]
            print(d)
            print(bubble([5, 1, 4, 2, 3]))
            m = [[0] * 2 for _ in range(2)]
            m[0][1], m[1][0] = 7, 8
            print(m)


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "[4, 2, 3, 1]\n[9, 2, 3, 1] 2\n[[3.0, 4.0], [1.0, 2.0]]\n2 1\n{'a': 0, 'b': 1}\n[1, 2, 3, 4, 5]\n[[0, 7], [8, 0]]\n"
    );
}

/// An import of a module the program cannot have (a third-party package, or
/// a standard-library module the compiler does not support) is refused at the
/// import, with its line. It was skipped with a warning, and every use then
/// failed with a hint that could not help.
#[test]
fn an_import_of_a_module_the_program_cannot_have_is_refused() {
    for (source, module) in [
        (
            "import numpy as np\n\ndef f() -> int:\n    return 1\n",
            "numpy",
        ),
        ("from pandas import DataFrame\n", "pandas"),
        ("import os\nimport sqlite3\n", "sqlite3"),
        ("def f() -> int:\n    import boto3\n    return 1\n", "boto3"),
    ] {
        let err = try_compile(source).expect_err("an unknown module must be refused");
        assert!(err.contains(&format!("cannot import '{module}'")), "{err}");
        assert!(err.contains("(at line"), "{err}");
    }
    // Annotations' modules, a guarded import, and the program's own modules
    // are imported as before.
    let fine = "from __future__ import annotations\nfrom typing import Optional\n\
                from collections.abc import Iterator\n\
                try:\n    import ujson as json\nexcept ImportError:\n    import json\n\n\
                def f(x: Optional[int]) -> int:\n    return 1\n";
    try_compile(fine).expect("annotation modules and a guarded import compile");
    let module = "def helper() -> int:\n    return 41\n";
    let main = "import helpers\n\ndef f() -> int:\n    return helpers.helper() + 1\n";
    try_compile_multi(&[("helpers.py", module), ("main.py", main)])
        .expect("a module the program provides is imported");
}

/// `zip()` and `enumerate()` outside a walk are CPython's iterator objects,
/// which a list would answer differently for, so they stay refused; so does
/// one over an expression that would be evaluated once per element.
#[test]
fn zip_outside_a_walk_is_still_refused() {
    refused(
        r#"
        def main() -> None:
            z = zip([1], [2])
            print(z)
        "#,
        "call to 'zip'",
    );
    refused(
        r#"
        def pairs() -> list[int]:
            return [1, 2]

        def main() -> None:
            print([a + b for a, b in zip(pairs(), pairs())])
        "#,
        "zip() of an expression is not supported here",
    );
}

/// The scan types a collection literal's elements as one type, a part one
/// does not know taking the other's (`[[], [0]]` is a list of int lists), and
/// any conflict leaves the literal to code generation, which unifies
/// instances to their common base. A conflict taken up again by a later
/// element typed `[Sq(), Tri(), Sq(), Tri()]` as a list of `Sq`.
#[test]
fn a_literal_s_elements_unify_as_code_generation_does() {
    let src = dedent(
        r#"
        class Shape:
            def area(self) -> int:
                return 0


        class Sq(Shape):
            def area(self) -> int:
                return 4


        class Tri(Shape):
            def area(self) -> int:
                return 3


        def main():
            lists = [[], [0], [], [1, 2]]
            print([len(x) for x in lists if x], len(lists[3]))
            shapes = [Sq(), Tri(), Sq(), Tri()]
            print([s.area() for s in shapes])
            pairs = [("a", 1), ("b", -2)]
            print({k: v * 10 for k, v in pairs})


        if __name__ == "__main__":
            main()
        "#,
    );
    assert_eq!(
        run_main(&src, "", &[]).stdout,
        "[1, 2] 2\n[4, 3, 4, 3]\n{'a': 10, 'b': -20}\n"
    );
}

/// A loop over `items()`, `keys()`, or `values()` of a `Counter`, or another
/// dict-like class, that a module variable holds. The variable had no type in
/// the pass that writes the loop, so the instance was walked as if it were a
/// dict: `for k, v in c.items()` printed `0 1650548992`.
#[test]
fn a_top_level_loop_over_a_counter_walks_its_dict() {
    let src = dedent(
        r#"
        from collections import ChainMap, Counter, OrderedDict, UserDict, defaultdict


        class Raised(UserDict[str, int]):
            def __getitem__(self, k: str) -> int:
                return self.data[k] + 100


        c = Counter("aab")
        for k, v in c.items():
            print(k, v)
        for k in c.keys():
            print(k)
        for v in c.values():
            print(v)
        d = OrderedDict([("x", 1), ("y", 2)])
        for k, v in d.items():
            print(k, v)
        groups: defaultdict[str, list[int]] = defaultdict(list)
        groups["p"].append(3)
        for name, xs in groups.items():
            print(name, xs)
        r = Raised({"a": 1})
        for k, v in r.items():
            print(k, v)
        m = ChainMap({"a": 1}, {"b": 2})
        for k, v in m.items():
            print(k, v)


        def refill() -> None:
            global c
            c = Counter("zz")


        def total() -> int:
            n = 0
            for v in c.values():
                n += v
            return n


        def shadow() -> list[str]:
            c = {"local": 1}
            return [k for k in c.keys()] + [str(v) for v in c.values()]


        print(total(), shadow())
        refill()
        for k, v in c.items():
            print(k, v)
        "#,
    );
    let run = run_main(&src, "", &[]);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"a 2
b 1
a
b
2
1
x 1
y 2
p [3]
a 101
b 2
a 1
3 ['local', '1']
z 2
"#
    );
}

/// `cls` is the class a classmethod is called on, and an override is reached
/// from an instance or from `cls`. `cls` was the class defining the method, so
/// `Square.count()` read `Shape.sides`, `Square.make()` made a `Shape`, and
/// `self.unit()` ran the base's version of a static method.
#[test]
fn a_classmethod_gets_the_class_it_is_called_on() {
    let src = dedent(
        r#"
        class Shape:
            sides = 0
            label = "shape"

            def __init__(self, n: int = 2):
                self.n = n

            @classmethod
            def count(cls) -> int:
                return cls.sides

            @classmethod
            def make(cls, n: int) -> "Shape":
                return cls(n)

            @classmethod
            def blank(cls) -> "Shape":
                return cls()

            @classmethod
            def named(cls) -> "Shape":
                return cls(n=cls.sides)

            @classmethod
            def tag(cls, mark: str = "!") -> str:
                return cls.__name__ + mark

            @staticmethod
            def unit() -> str:
                return "cm"

            @classmethod
            def full(cls) -> str:
                return cls.tag() + cls.unit() + cls.label

            def show(self) -> str:
                return self.tag() + self.unit() + str(self.n) + str(self.count())


        class Square(Shape):
            sides = 4
            label = "square"

            @classmethod
            def tag(cls, mark: str = "?") -> str:
                return "<" + super().tag(mark) + ">"

            @staticmethod
            def unit() -> str:
                return "mm"


        class Wide(Shape):
            sides = 8

            def __init__(self, n: int = 7):
                super().__init__(n * 10)


        class Pair(Shape):
            def __init__(self, a: int, b: int):
                super().__init__(a + b)


        class Oops(Exception):
            @classmethod
            def because(cls, why: str) -> "Oops":
                return cls(why)


        class Worse(Oops):
            pass


        print(Shape.count(), Square.count(), Wide.count(), Pair.count())
        print(Shape.full(), Square.full(), Wide.full())
        for s in [Shape.make(1), Square.make(2), Wide.make(3), Square.blank(), Wide.blank(), Square.named()]:
            print(s.show(), type(s).__name__, isinstance(s, Wide))
        xs: list[Shape] = [Shape(), Square(), Wide(), Pair(1, 2)]
        print([x.make(5).show() for x in xs[:3]], [x.count() for x in xs], [x.unit() for x in xs])
        try:
            raise Worse.because("rain")
        except Worse as e:
            print(type(e).__name__, e)
        "#,
    );
    let run = run_main(&src, "", &[]);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"0 4 8 0
Shape!cmshape <Square?>mmsquare Wide!cmshape
Shape!cm10 Shape False
<Square?>mm24 Square False
Wide!cm308 Wide True
<Square?>mm24 Square False
Wide!cm708 Wide True
<Square?>mm44 Square False
['Shape!cm50', '<Square?>mm54', 'Wide!cm508'] [0, 4, 8, 0] ['cm', 'mm', 'cm', 'cm']
Worse rain
"#
    );
}

/// A dataclass takes its bases' fields first, compares only with its own
/// class, prints the instance's class, and runs `__post_init__`. It took its
/// own fields alone, `Plain(1) == Point(1)` was True, a subclass printed its
/// base's name (a named tuple's too), and `__post_init__` never ran.
#[test]
fn a_dataclass_has_its_bases_fields() {
    let src = dedent(
        r#"
        from collections import namedtuple
        from dataclasses import dataclass
        from typing import NamedTuple


        @dataclass
        class Point:
            x: int
            y: int = 7

            def __post_init__(self) -> None:
                self.y = self.y + 1


        class Plain(Point):
            pass


        @dataclass
        class Deep(Plain):
            z: int = 3


        @dataclass
        class Last(Deep):
            y: int = 20
            tag: str = "t"


        @dataclass
        class Named:
            name: str


        @dataclass
        class Both(Point, Named):
            y: int = 1


        class Pt(NamedTuple):
            a: int
            b: int


        class Sub(Pt):
            pass


        V = namedtuple("V", "a b")

        print(Point(1), Plain(1), Deep(1), Deep(1, 2, 4), Last(1), Last(1, 2, 3, "k"), Last(x=5, tag="m"))
        print(Both("n", 3), Deep(1) == Deep(1), Deep(1) == Deep(2))
        p: Point = Plain(1)
        q: Point = Point(1)
        print(p == q, p == Plain(1), q == Point(1), p != q, [p], str(p))
        s: Pt = Sub(3, 4)
        print(s, Pt(1, 2), s == Pt(3, 4), s._replace(a=9), Sub._make([5, 6]), V(1, 2))
        "#,
    );
    let run = run_main(&src, "", &[]);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"Point(x=1, y=8) Plain(x=1, y=8) Deep(x=1, y=8, z=3) Deep(x=1, y=3, z=4) Last(x=1, y=21, z=3, tag='t') Last(x=1, y=3, z=3, tag='k') Last(x=5, y=21, z=3, tag='m')
Both(name='n', x=3, y=2) True False
False True True True [Plain(x=1, y=8)] Plain(x=1, y=8)
Sub(a=3, b=4) Pt(a=1, b=2) True Sub(a=9, b=4) Sub(a=5, b=6) V(a=1, b=2)
"#
    );
}

/// `self.v` is the instance's value once it has one and its class's until
/// then, whichever class sets it. A field read 0 until it was assigned, and a
/// method of the base read the class's value after a subclass set its own.
#[test]
fn an_instance_reads_its_class_until_it_has_its_own() {
    let src = dedent(
        r#"
        class Job:
            tries = 1
            name = "job"
            rate = 1.5
            hook = None
            seen: list[int] = []

            def run(self) -> str:
                hook = "-" if self.hook is None else self.hook.call()
                return f"{self.name} {self.tries} {self.rate} {hook}"

            def again(self) -> None:
                self.tries += 1

            def keep(self, x: int) -> None:
                self.seen.append(x)

            def own(self) -> None:
                self.seen = [0]


        class Hook:
            def __init__(self, n: int):
                self.n = n

            def call(self) -> str:
                return "h" + str(self.n)


        class Fast(Job):
            def __init__(self):
                self.name = "fast"
                self.hook = Hook(3)


        class Tuned(Fast):
            tries = 5

            def tune(self, rate: float) -> None:
                self.rate = rate


        class Early(Job):
            def __init__(self):
                self.first = len(self.name)
                self.name = "early"


        jobs: list[Job] = [Job(), Fast(), Tuned(), Early()]
        print([j.run() for j in jobs])
        for j in jobs:
            j.again()
        print([j.tries for j in jobs], Job.tries, Tuned.tries, Early().first)
        Job.tries = 50
        print([j.tries for j in jobs], Fast().tries, Tuned().tries)
        t = Tuned()
        print(t.rate)
        t.tune(2.5)
        print(t.run(), Tuned().run())
        jobs[0].keep(1)
        jobs[1].own()
        jobs[1].keep(2)
        print([j.seen for j in jobs], Job.seen)
        jobs[2].seen += [3]
        print(Job.seen, jobs[2].seen)
        "#,
    );
    let run = run_main(&src, "", &[]);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"['job 1 1.5 -', 'fast 1 1.5 h3', 'fast 5 1.5 h3', 'early 1 1.5 -']
[2, 2, 6, 2] 1 5 3
[2, 2, 6, 2] 50 5
1.5
fast 5 2.5 h3 fast 5 1.5 h3
[[1], [0, 2], [1], [1]] [1]
[1, 3] [1, 3]
"#
    );
}

/// A call that reaches an override takes the override's defaults, an
/// assignment its property setter, and `__x` belongs to the class that writes
/// it. The base's defaults and setter were used, and the two classes shared
/// one `__x`. A list is also extended in place through a module variable.
#[test]
fn an_override_brings_its_defaults_setter_and_private_names() {
    let src = dedent(
        r#"
        class Base:
            def __init__(self):
                self.__secret = 1
                self._size = 1.5

            def f(self, k: int = 2, s: str = "a") -> str:
                return s * k

            def call(self) -> str:
                return self.f() + self.f(s="z")

            def secret(self) -> int:
                return self.__secret

            def __hidden(self) -> str:
                return "base"

            def hidden(self) -> str:
                return self.__hidden()

            @property
            def size(self) -> float:
                return self._size

            @size.setter
            def size(self, v: float) -> None:
                self._size = v


        class Derived(Base):
            def __init__(self):
                super().__init__()
                self.__secret = 5

            def f(self, k: int = 3, s: str = "b") -> str:
                return s * k + "."

            def own(self) -> int:
                self.__secret += 1
                return self.__secret

            def __hidden(self) -> str:
                return "derived"

            def mine(self) -> str:
                return self.__hidden()

            @property
            def size(self) -> float:
                return self._size + 100

            @size.setter
            def size(self, v: float) -> None:
                self._size = v * 2


        class Third(Derived):
            pass


        for x in [Base(), Derived(), Third()]:
            print(x.f(), x.f(1), x.f(s="q"), x.f(k=2), x.call(), x.secret(), x.hidden())
            x.size = 4.5
            print(x.size)
        d = Derived()
        print(d.own(), d.own(), d.secret(), d.mine(), d.hidden())


        class Box:
            def __init__(self):
                self.xs = [1]


        b = Box()
        alias = b.xs
        b.xs += [2]
        print(alias, b.xs)
        "#,
    );
    let run = run_main(&src, "", &[]);
    assert_eq!(run.stderr, "");
    assert_eq!(
        run.stdout,
        r#"aa a qq aa aazz 1 base
4.5
bbb. b. qqq. bb. bbb.zzz. 1 base
109.0
bbb. b. qqq. bb. bbb.zzz. 1 base
109.0
6 7 1 derived base
[1, 2] [1, 2]
"#
    );
}

/// What these cannot answer is refused, not guessed.
#[test]
fn what_inheritance_cannot_answer_is_refused() {
    let cases = [
        (
            "from dataclasses import dataclass\n\n@dataclass\nclass A:\n    x: int = 1\n\n@dataclass\nclass B(A):\n    y: int\n\ndef f() -> int:\n    return 1\n",
            "non-default argument 'y' follows default argument 'x' in dataclass 'B'",
        ),
        (
            "class A:\n    def f(self, x: int, y: int) -> int:\n        return x - y\n\nclass B(A):\n    def f(self, y: int, x: int) -> int:\n        return x - y\n\ndef f(a: A) -> int:\n    return a.f(x=5, y=1)\n",
            "may reach 'B.f', which does not take 'x' in the same place",
        ),
        (
            "class A:\n    def f(self, x: int = 1) -> int:\n        return x\n\nclass B(A):\n    def f(self, x: int) -> int:\n        return x\n\ndef f(a: A) -> int:\n    return a.f()\n",
            "the override 'B.f' has no constant default for",
        ),
        (
            "class A:\n    @classmethod\n    def of(cls, n: int) -> int:\n        return n\n\nclass B(A):\n    @classmethod\n    def of(cls, n: int, m: int) -> int:\n        return n * m\n\ndef f(a: A) -> int:\n    return a.of(1)\n",
            "'of' is overridden below 'A' as another kind of method, or with other parameters",
        ),
        (
            "class A:\n    def __init__(self, n: int):\n        self.n = n\n    @classmethod\n    def make(cls) -> \"A\":\n        return cls()\n\ndef f() -> int:\n    return A.make().n\n",
            "A() missing required argument: 'n'",
        ),
    ];
    for (src, want) in cases {
        let err = try_compile(src).expect_err("refused");
        assert!(err.contains(want), "{want}\n{err}");
    }
    // An override with other parameters is fine where the class is named.
    let src = "class A:\n    @classmethod\n    def of(cls, n: int) -> int:\n        return n\n\nclass B(A):\n    @classmethod\n    def of(cls, n: int, m: int) -> int:\n        return n * m\n\ndef f() -> int:\n    return A.of(1) + B.of(2, 3)\n";
    assert_eq!(call_i32(src, "f"), 7);
}
