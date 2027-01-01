//! The same source compiles to the same bytes, every time.
//!
//! Hash maps are seeded anew each time one is made, so a map walked while code
//! is written out, or while anything is numbered, gives another module on the
//! next compilation, in one process as in two. Each program here is compiled
//! several times over: an order of two comes out the same by chance half the
//! time, and never in all of them.

#[path = "../utils/harness.rs"]
mod harness;

use harness::{dedent, try_compile};

/// How many times each program is compiled.
const TIMES: usize = 8;

/// What a compilation gave: the module, or the error's whole text.
fn outcome(result: anyhow::Result<Vec<u8>>) -> Result<Vec<u8>, String> {
    result.map_err(|e| format!("{e:#}"))
}

/// Compile with `compile` over and over; what it gives must not vary.
fn steady(what: &str, compile: impl Fn() -> Result<Vec<u8>, String>) -> Result<Vec<u8>, String> {
    let first = compile();
    for turn in 1..TIMES {
        match (&first, &compile()) {
            (Ok(a), Ok(b)) => {
                let at = a.iter().zip(b).position(|(x, y)| x != y);
                assert!(
                    a == b,
                    "{what}: compilation {turn} gave another module: {} bytes, then {}, which \
                     differ from byte {at:?}",
                    a.len(),
                    b.len()
                );
            }
            (Err(a), Err(b)) => assert_eq!(a, b, "{what}: compilation {turn} gave another error"),
            _ => panic!("{what}: compiles at times and is refused at others"),
        }
    }
    first
}

/// The program compiles, to the same module each time.
fn steady_module(what: &str, source: &str) {
    let source = dedent(source);
    if let Err(e) = steady(what, || try_compile(&source)) {
        panic!("{what}: {e}");
    }
}

/// The program is refused, with the same words each time.
fn steady_refusal(what: &str, source: &str) -> String {
    let source = dedent(source);
    steady(what, || try_compile(&source)).expect_err("refused")
}

/// Instances with fields of their own beside class variables of the same
/// names: each such field has a flag, whose place in the instance is given
/// out in turn.
#[test]
fn fields_over_class_variables() {
    steady_module(
        "shadowing fields",
        r#"
        class Job:
            tries = 1
            name = "job"
            rate = 1.5
            seen: list[int] = []

            def run(self) -> str:
                return f"{self.name} {self.tries} {self.rate}"

            def again(self) -> None:
                self.tries += 1

            def rename(self, name: str) -> None:
                self.name = name

            def slow(self) -> None:
                self.rate = 0.5

            def own(self) -> None:
                self.seen = [0]

        class Fast(Job):
            def start(self) -> None:
                self.tries = 9

        def go() -> str:
            job = Fast()
            job.start()
            job.again()
            return job.run()
        "#,
    );
}

/// The functions of a module written in Python that are compiled for the
/// types they are called with: each one's name is a string in the module.
#[test]
fn standard_library_templates() {
    steady_module(
        "templates",
        r#"
        import bisect
        import heapq
        import operator

        def go() -> int:
            heap = [5, 1, 4]
            heapq.heapify(heap)
            heapq.heappush(heap, 2)
            at = bisect.bisect_left(sorted(heap), 4)
            return at + operator.add(heapq.heappop(heap), 3)
        "#,
    );
}

/// Classes the compiler makes, one per element type, in the order it finds
/// the types, and the generators their constructors can be given.
#[test]
fn collections_made_per_type() {
    steady_module(
        "collections",
        r#"
        from collections import Counter, OrderedDict, UserDict, UserList, defaultdict, deque

        class Ages(UserDict[str, int]):
            pass

        class Names(UserList[str]):
            pass

        class Marks(UserList[int]):
            pass

        def evens():
            yield 2
            yield 4

        def odds():
            yield 1
            yield 3

        def go() -> int:
            letters = Counter("banana")
            numbers = Counter(evens())
            line = deque(odds())
            groups: defaultdict[str, list[int]] = defaultdict(list)
            groups["a"].append(1)
            order: OrderedDict[int, str] = OrderedDict()
            order[1] = "x"
            ages = Ages()
            ages["ada"] = 36
            names = Names(["a", "b"])
            marks = Marks([1, 2])
            total = letters["a"] + numbers[2] + len(line) + len(groups) + len(order)
            return total + ages["ada"] + len(names) + len(marks)
        "#,
    );
}

/// A decorator's own variables become globals of the module, and lambdas and
/// `with` blocks are numbered as they are met.
#[test]
fn decorators_closures_and_with_blocks() {
    steady_module(
        "decorators and closures",
        r#"
        def counted(f):
            first = 1
            second = 2
            third = 3
            def wrapper(x: int) -> int:
                nonlocal first, second, third
                first += 1
                second += first
                third += second
                return f(x) + third
            return wrapper

        @counted
        def double(x: int) -> int:
            return x * 2

        class Scope:
            def __enter__(self) -> int:
                return 1

            def __exit__(self, kind, value, trace) -> None:
                pass

        def go() -> int:
            pairs = sorted([(2, "b"), (1, "a")], key=lambda p: p[0])
            least = min([3, 1, 2], key=lambda n: -n)
            with Scope() as one:
                with Scope() as other:
                    return double(one + other) + len(pairs) + least
        "#,
    );
}

/// A program with several mistakes names the same one first, or lists them in
/// the same order.
#[test]
fn errors_in_one_order() {
    let error = steady_refusal(
        "undefined globals",
        r#"
        def go() -> int:
            global alpha, beta, gamma, delta, epsilon
            return 1
        "#,
    );
    assert!(error.contains("alpha"), "{error}");
    let error = steady_refusal(
        "nonlocals of nothing",
        r#"
        def outer() -> int:
            def inner() -> int:
                nonlocal alpha, beta, gamma, delta, epsilon
                return 1
            return inner()
        "#,
    );
    assert!(error.contains("alpha"), "{error}");
}

/// A project's files are compiled in one order, whatever order the directory
/// lists them in.
#[test]
fn a_project_directory() {
    let dir = std::env::temp_dir().join(format!("waspy_reproducible_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the project");
    for name in ["ash", "birch", "cedar", "elm", "fir", "oak"] {
        let source = format!(
            "class {class}:\n    label = \"{name}\"\n\n    def text(self) -> str:\n        \
             return self.label\n\n\ndef {name}() -> str:\n    return {class}().text()\n",
            class = name.to_uppercase()
        );
        std::fs::write(dir.join(format!("{name}.py")), source).expect("written");
    }
    let compiled = steady("a project", || {
        outcome(waspy::compile_python_project(&dir, false))
    });
    let listed: Vec<Vec<String>> = (0..TIMES)
        .map(|_| {
            let files = waspy::get_python_project_metadata(&dir).expect("metadata");
            files.into_iter().map(|(path, _)| path).collect()
        })
        .collect();
    std::fs::remove_dir_all(&dir).expect("removed");
    compiled.expect("the project compiles");
    assert!(listed.iter().all(|l| *l == listed[0]), "{listed:?}");
    assert_eq!(listed[0].first().map(String::as_str), Some("ash.py"));
}

/// The runtime `asyncio` and an HTTP client bring: the largest the compiler
/// writes, with lambdas and `with` blocks of its own.
#[test]
fn an_http_client() {
    steady_module(
        "an HTTP client",
        r#"
        import asyncio
        import httpx

        async def main() -> None:
            async with httpx.AsyncClient(base_url="https://api.test") as client:
                r = await client.get("/scores")
                print(r.status_code, r.json())

        if __name__ == "__main__":
            asyncio.run(main())
        "#,
    );
}
