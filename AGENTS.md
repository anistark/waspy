# AGENTS.md — AI Coding Agent Instructions for Waspy

> Instructions for Claude Code, pi, Cursor, Copilot, and other AI coding agents working on this project.

---

## Project Overview

**Waspy** is a Python-to-WebAssembly compiler written in Rust. It parses Python source, lowers it to an intermediate representation (IR), generates a WebAssembly binary, and optimizes it. It is shipped as a **Rust library**, a thin **`waspy` command line** over it (`src/bin/waspy.rs`: `build`, `check`, `run`), and an optional [wasmrun](https://github.com/anistark/wasmrun) compilation plugin.

- **Repository:** https://github.com/anistark/waspy
- **Crate:** https://crates.io/crates/waspy
- **License:** MIT
- **Minimum Rust Version:** 1.70 (declared in `Cargo.toml`)
- **CI / Recommended Rust Version:** 1.97 (what GitHub Actions builds and lints with)

---

## ⚠️ The Compilation Pipeline — Read This First

Waspy is a **single linear compiler pipeline**. Every public entry point in `src/lib.rs` flows through the same stages. Understand this pipeline before touching anything — most changes belong to exactly one stage, and breaking the contract between stages breaks the whole compiler.

```
[Python source code]
        ↓   core/parser.rs        : rustpython-parser, its tree turned into the compiler's
        ↓                            own (core/ast.rs, core/parser/tree.rs)
        ↓   core/version_checks.rs: `sys.version_info` checks decided for the target
        ↓                            version (core/target.rs), the branch not taken dropped
[Python AST]
        ↓   ir/private_names.rs   : mangle(): `__x` in a class is `_Class__x`
        ↓   ir/imports.rs         : resolve_module_bindings(): every way of binding
        ↓                            a module made an import of its own name (aliases,
        ↓                            imports in a function, constant importlib calls;
        ↓                            a computed import_module() loads through the host)
        ↓   ir/pystdlib.rs        : embed(): the modules written in Python that the
        ↓                            program imports (src/ir/pystdlib/*.py: argparse,
        ↓                            csv, pathlib, ..., and the package shims pydantic,
        ↓                            fastapi, httpx, requests, anthropic) placed ahead
        ↓                            of it, renamed __py_<module>_<name>; its pydantic
        ↓                            models and FastAPI routes written out (ir/shims.rs),
        ↓                            its Enum classes too
        ↓   ir/converter.rs       : lower_ast_to_ir() → IRModule (top-level statements
        ↓                            become run functions, ir/toplevel.rs), then the module
        ↓                            passes, in this order:
        ↓                              ir/bases.rs            record, borrow (the bases
        ↓                                                     other files define)
        ↓                              ir/dataclasses.rs      write_methods
        ↓                              ir/logging/            lower_logging
        ↓                              ir/re/                 lower_re
        ↓                              ir/json.rs             lower_json
        ↓                              ir/decorate.rs         apply_user_decorators
        ↓                              ir/metaclasses.rs      apply_metaclasses
        ↓                              ir/js_proxies.rs       lower_js_proxies
        ↓                              ir/finalize.rs         lift_nested_functions
        ↓                              ir/partials.rs         lower_partials
        ↓                              ir/datetime/           lower_datetime
        ↓                              ir/finalize.rs         resolve_keyword_arguments
        ↓                              ir/context_managers.rs desugar_with_statements
        ↓                              ir/itertools.rs        lower_itertools
        ↓                              ir/collections/        lower_collections
        ↓                              ir/bytearray.rs        lower_bytearray
        ↓                              ir/dict_views.rs       lower_dict_views
        ↓                              ir/generators.rs       transform_generators
        ↓                              ir/pyodide_http.rs     lower_pyodide_http
        ↓                              ir/coroutines.rs       lower_coroutines
        ↓                                                     (+ ir/asyncio.rs,
        ↓                                                        ir/asyncio_sync.rs)
        ↓                              ir/finalize.rs         finalize_module
        ↓                              ir/bases.rs            give_back
[IR Module]
        ↓   ir/decorators.rs      : DecoratorRegistry::apply_decorators()
        ↓   ir/entry_points.rs    : detect_entry_points() / add_entry_point_to_module()
[IR Module + entry points]
        ↓   compiler/module.rs     : compile_ir_module(): places each file's top level
        ↓                            in CPython's order (compiler/start.rs), adds the
        ↓                            `str` method helpers the program calls
        ↓                            (ir/str_methods.rs) and, in a module using the
        ↓                            JavaScript bridge, its names and export wrappers
        ↓                            (compiler/js.rs), the dynamic-value runtime when a
        ↓                            value is `Any` (ir/dynamic.py, grafted and compiled
        ↓                            again), each embedded template's instances for the
        ↓                            types its calls pass (ir/pystdlib.rs, compiled again
        ↓                            until none is missing), appends __module_init for
        ↓                            non-constant module/class definitions, then
        ↓                            wasm-encoder → raw WASM (start section runs the init;
        ↓                            a module using the bridge runs it on first use,
        ↓                            from __waspy_init)
[Raw WASM binary]
        ↓   optimize/wasm.rs       : optimize_wasm() (Binaryen), only if options.optimize
        ↓                            and the default `optimize` feature is on
[Optimized WASM binary]
        ↓   compiler/component.rs  : componentize(), only for a module importing
        ↓                            wasi:http (a program making HTTP requests,
        ↓                            compiler/http.rs): component-type metadata and the
        ↓                            preview 1 adapter, under the default `wasi-http`
        ↓                            feature (lib.rs: as_component_if_needed)
[WASM component, for a program making HTTP requests; otherwise the module above]
```

### The Stages

| Stage | Module | Responsibility | Key entry point |
|-------|--------|----------------|-----------------|
| **1. Parse** | `src/core/parser.rs` | Python text → the compiler's own AST (`src/core/ast.rs`) via `rustpython-parser`, with `sys.version_info` checks decided for the target version | `parse_python()` |
| **2. Lower (IR)** | `src/ir/imports.rs`, `src/ir/pystdlib.rs`, `src/ir/converter.rs` + the module passes | Private names mangled (`private_names::mangle`) and module bindings resolved on the AST (`resolve_module_bindings`), the modules written in Python embedded on the AST (`ir::pystdlib::embed`, with `ir::shims` writing out pydantic models and FastAPI routes), then AST → typed `IRModule` (functions, classes, variables, imports, memory layout), then the passes that desugar what codegen does not see: the standard-library modules written out in IR (`logging`, `re`, `json`'s classes, `functools.partial`, `datetime`, `itertools`, `collections`, `pyodide.http`), the `bytearray` builtin, `create_proxy` callables, user decorators, metaclasses, nested functions, keyword arguments, `with`, loops over `.items()`/`.keys()`/`.values()`, generators, and coroutines with the `asyncio` runtime | `lower_ast_to_ir()` |
| **3. Transform** | `src/ir/decorators.rs`, `src/ir/entry_points.rs` | Apply decorators; detect/inject `__main__` entry points | `DecoratorRegistry`, `detect_entry_points()` |
| **4. Codegen** | `src/compiler/` | IR → WASM bytecode via `wasm-encoder`, plus the runtime helpers and WASI imports the program uses, the `waspy_js` imports when it uses the JavaScript bridge (`compiler/js.rs`), the `wasi:http` imports when it makes HTTP requests (`compiler/http.rs`), and, once it allocates, the allocator and collector (`compiler/gc.rs`), validated before it is returned | `compile_ir_module()` |
| **5. Optimize** | `src/optimize/wasm.rs` | Shrink/optimize WASM via Binaryen | `optimize_wasm()` |
| **6. Componentize** | `src/compiler/component.rs` | A module importing `wasi:http` made a component (WIT world from `src/compiler/wit/`, the preview 1 adapter for its other imports); any other module untouched | `componentize()` |

### Critical Rules

1. **Respect stage boundaries.** The parser knows nothing about WASM. The IR knows nothing about `wasm-encoder`. Codegen consumes IR and never re-parses Python. Don't reach across stages or smuggle Python AST types into codegen.

2. **`IRType` is the type-system contract** (`src/ir/types.rs`). It is the single source of truth for types across IR and codegen. When you add a Python type, add the `IRType` variant first, then handle it in the converter, the compiler, and `type_to_string()` in `src/lib.rs` — all of them, or the build breaks.

3. **Memory layout is computed in the IR, consumed in codegen.** `MemoryLayout` (on `IRModule`) holds string/bytes offsets and the object heap layout. When merging modules (multi-file compilation), layouts are merged via `memory_layout.merge_from()`. Don't hardcode memory offsets in codegen — read them from the layout.

4. **Codegen must emit valid WASM, and scratch locals do not survive nested emission.** The compiler reserves `SCRATCH_LOCALS` (`src/compiler/context.rs`) temporary locals per function for straight-line bookkeeping. Anything that must stay alive while another expression is emitted (a container pointer while its key and value are emitted, a search value while its container is, a literal's block while its elements are, a virtual call's receiver while its arguments are) goes in a **held slot** from `ctx.hold()` / `ctx.release_held()` (or `hold_f64()` for floats), never in `temp_local + N`. Nested emission runs arbitrary codegen over the scratch run, so a value parked there is silently overwritten. Held slots are locals, so they are also private to each activation, which is what keeps recursion from overwriting them. All memory access must be bounds-aware and use the layout offsets.

5. **Optimization is optional and last.** `optimize_wasm()` (Binaryen) runs only when `CompilerOptions::optimize` is set. Never make correctness depend on the optimizer — the unoptimized binary must already be valid and correct.

6. **stdlib modules are compiled, not interpreted.** There is no Python interpreter at runtime. `src/stdlib/` holds the allowlist of modules (`is_stdlib_module()`) and folds their constants. A module's functions are implemented one of two ways: as codegen in `src/compiler/stdlib/` (inline WASM and runtime helpers: `math`, `random`, `os`, `json`, `functools`), or as classes and functions written out in IR by a module pass (`src/ir/datetime/`, `src/ir/logging/`, `src/ir/re/`, `src/ir/json.rs`, `src/ir/collections/`, `src/ir/itertools.rs`, `src/ir/partials.rs`, and `src/ir/asyncio.rs`, which `ir::coroutines` writes out), which are then compiled like the program's own code. The `bytearray` builtin is written the same way (`src/ir/bytearray.rs`), though it belongs to no module. `js` and `pyodide` are not modules of either kind: they are the JavaScript bridge (`compiler::js`), whose operations resolve by name in the host when the program runs. Choose IR when the module is mostly objects and algorithms CPython writes in Python; choose codegen when values' static types decide the code (`json.dumps` of a declared type). A module can be both: `json`'s `JSONEncoder` and `JSONDecoder` are IR classes holding the options as fields, and their `encode()` / `decode()` calls are the codegen writer and parser (`compiler::stdlib::json::emit_instance_call`), which read those options at run time. A helper that is a loop over characters or a parser can also be written as Python source in the supported subset and lowered through the front end (`ir::embedded`: `lower`, `graft`), as `str.translate`, `str.maketrans`, and `str.encode` to a one-byte encoding are (`ir::str_methods::PYTHON_HELPERS`), and `re`'s parser and compiler for a pattern computed at run time (`src/ir/re/runtime.py`); it is compiled like the program's own code, holds to the subset's own refusals, takes an internal prefix, and uses no lambda or nested `def`, whose lifted names would collide with the program's. Only its functions and classes are added to the module, so its module-level constants are numbers named in capitals, which `embedded::lower` folds into the code. A whole module that CPython writes in Python, or that is short in Python, is a third way: its source in the subset under `src/ir/pystdlib/` (registered in `ir::pystdlib::MODULES`: `argparse`, `csv`, `pathlib`, `textwrap`, `heapq`, ..., and the third-party shims `pydantic`, `fastapi`, `httpx`, `requests`, `anthropic`), embedded on the AST ahead of the program by `ir::pystdlib::embed` so every pass treats it as the program's code. Its untyped functions, classes, and methods are templates, instantiated per the argument types their calls pass (`pystdlib::Instance`, through `compile_ir_module`'s retry loop). What a module does with the program's own classes or functions (an argparse `Namespace`, an `Enum`, a pydantic model, FastAPI routes) is written out from the program's syntax tree as source there (`ir::pystdlib`, `ir::shims`).

7. **A construct either gives Python's answer or fails loudly.** This is the correctness rule the project is built on, and it outranks coverage: a construct the compiler does not implement must be *rejected*, never accepted and ignored. Never emit a placeholder value for something unhandled: an `I32Const(0)` in a `_ =>` arm is a silently wrong answer. Use `CompilationContext::report` (which collects errors while the whole module is still walked) for a codegen-stage refusal, or return an `unsupported_feature` error from the converter for one the IR can see. The exceptions are the short list under "Where the answer differs" on the website's limitations page (`docs/src/docs/limitations.md`). Integer width is not one: `int` is an i32, and a result past it raises `OverflowError` (checked `+`, `-`, `*`, `**`, `<<`, `abs()`, `sum()`, `int()`, trapping where nothing can catch it), which the numbers page states (`docs/src/docs/numbers.md`). Adding to that list is a decision, not a way to finish a feature. An annotation is not an exception: CPython keeps a value whatever it says, so a value of another kind than its place declares (an int where a float is, a bool where an int is) is refused rather than converted into a different printed answer (see the gotcha on stored numbers).

8. **The module passes run in a fixed order, and each relies on the ones before it.** Before any pass, the classes this file's derive from in other files are borrowed (`ir::bases::borrow`, undone by `give_back` after the last one) and dataclasses get their methods (`ir::dataclasses`, which needs every base's fields), so a pass reads a class through all of its bases. Of the passes, `logging`, `re`, and `json` go first: `logging` names each record's function from the program's own function names, before decorators and lifting rename them, and all three rewrite calls the later passes then see as ordinary method calls (`json` turns `dumps(o, cls=C)` into `C(...).encode(o)`, whose keywords the keyword pass then places). User decorators and metaclasses next (both read nested `def`s and `super()` calls as written, and specialize functions per use), then `create_proxy(f)` becomes a wrapper kept in a registry (`ir::js_proxies`), then nested functions are lifted, then `functools.partial` becomes closures over the lifted functions, then `datetime`'s classes are made (their constructor calls take keywords), then keyword arguments are placed (the later passes' expression walkers have wildcard arms that would skip an `IRExpr::Keyword`), then `with` is desugared (before generators, so a `with` inside a generator is a `try`/`finally` the generator pass already handles), then `itertools` and `collections` synthesize their generators and classes, and `bytearray`'s class is made (its methods are loops over lists, and its constructor calls take `<from>` variants by argument type), then loops over `.items()`/`.keys()`/`.values()` become dict walks or method calls (once every class with such a method exists, and before a generator method's loop is consumed), then generators become state classes, then `pyodide.http`'s `pyfetch` is written out (`ir::pyodide_http`), then coroutines do (`lower_coroutines`: last, so a loop over a generator inside a coroutine is already a `__next__` loop when its state class is built, and the `yield`s its suspensions are written with never reach the generator pass; it builds each state class with the generator pass's builder and writes `asyncio`'s classes once per result type a coroutine has). A new pass goes where what it consumes has been produced and what it produces is still handled. Before any of them, `ir::private_names` has mangled `__x` in class bodies (never in the compiler's own `<embedded>` sources, whose names start so), `ir::imports` has rewritten the AST and `ir::pystdlib` has embedded the modules written in Python (their names prefixed `__py_`), so no pass sees an alias of a module, an import inside a function, or a dynamic import with a constant name: a module is always its own name. A computed `importlib.import_module(name)` is the one import left to run time, as a call of the `__js_import` intrinsic.

9. **The collector sees only the root stack.** Memory is reclaimed by a conservative mark-and-sweep collector (`src/compiler/gc.rs`) that runs between statements. A reference held only in a WASM local or on the operand stack is invisible to it, and what it cannot see it frees. Three things keep one visible, and none is written by hand: a store to a named local that can hold a reference is mirrored in the function's frame (`compiler::emit::Function` does it for every `local.set`), a reference an expression reads out of the heap is pushed by `root_value` in `emit_expr` and every block `__alloc` hands out by `__alloc` itself, and a function returning a reference pushes it for its caller. A statement's temporaries are dropped when it ends (`end_statement`), so **a reference that has to outlive its statement goes in a named local**, registered in `locals_map` with a type that is not `Int`, `Bool`, or `Float` (the loop's `__iter_ptr_N` and a handler's caught value are the examples), never in a scratch or held slot. Inside one statement a raw pointer in a scratch or held local is fine, which is what every runtime sequence relies on. A local typed as a number is not mirrored, so never declare one that holds an address as an int. `just test-gc-stress` runs the suite with a collection at every statement and freed memory overwritten, which is what finds a reference this missed: run it after changing code generation.

10. **The output is the same every time.** The same source and options give the same bytes and the same error, in one process as in two. Rust seeds each `HashMap` and `HashSet` anew, so one walked where the order reaches the module (an offset, an address in the string table, the order functions or classes are made in) or decides which error comes first gives another answer on the next run. Look things up in them freely; to walk one there, sort it first or use a `BTreeMap` / `BTreeSet`. A name the compiler makes up takes its number from `core::numbering::next(Series::...)`, which counts from 0 in each compilation, never from a `static` counter. `tests/unit/reproducible.rs` compiles programs over and over and compares; a new pass that makes classes, functions, or strings gets a program there.

---

## After Every Set of Changes

After completing any set of changes, **always** run these in order:

1. **`just format`** — Format all Rust code (`cargo fmt --all`).
2. **`just lint`** — Run clippy with zero-warnings enforcement (`-D warnings`).
3. **`just test`** — Run the full test suite (`cargo test --all-features`).

For a full local CI-equivalent check:

4. **`just ci`**: runs format-check → lint → test → board-check (mirrors GitHub Actions).

After a change to code generation, also run **`just test-gc-stress`**: the same tests with a collection forced at every statement and freed memory overwritten, so a reference the collector cannot see fails a test instead of passing by luck (critical rule 9). CI runs it as a gate.

Or run the complete dev workflow in one shot:

5. **`just dev`** — format → format-check → lint → build → test.

Do not consider a change complete until these pass cleanly.

### Additional Housekeeping

- **Update `CHANGELOG.md`** for any user-facing change (new feature, fix, breaking change).
- **Keep `README.md` short**: installation, a quick start, and links to the docs site and `CONTRIBUTING.md`. Update it only when installation or the quick-start API changes. Supported features, limitations, the library API in detail, and the host interface live in the website's documentation (`docs/src/docs/`).
- **Update the website on every major change or feature update.** `docs/` is the user-facing website, an Eleventy + Tailwind CSS project (see "The website" below). Whenever you add or change a feature, supported type, stdlib module, or any user-visible behaviour, reflect it in the relevant documentation page under `docs/src/docs/` (`python-subset.md`, `numbers.md`, `limitations.md`, `not-supported.md`, `library.md`, `running.md`, `javascript.md`, `graphics.md`, and the shapes listed in `programs.njk`), and keep the modules board (`docs/src/_data/modules.json`) in sync with what the compiler actually supports. The changelog page renders `CHANGELOG.md` at build time. Don't let the published docs drift behind the code.
- **Version tags on the modules board name published releases only.** On the modules board (`docs/src/_data/modules.json`), a feature's `version` field is the release that shipped it. Work that is merged but not yet released is tagged `"upcoming"`, never a future or internal/planned version number. When a release ships, replace the `upcoming` tags of the features it contains with the actual release version.
- **The modules board is by Python version, its cards by category.** `docs/src/_data/python.json` lists the Python versions the board tracks, and the site builds a page per version (`/modules/` for the first, then `/modules/3.14/` and on), each holding every feature up to that version. A card has a `section` (Language, Built-in types, Standard library, or Platform); its status is computed per page, never stored. A feature with no `python` field is the first version's. One that a later version adds or changes carries `"python": "3.15"`, `"change": "new"` or `"changed"`, and a `ref` (`label` and `url`: its PEP or the What's New section). Tracking a new Python version means an entry in `python.json` plus its items, curated from its What's New page to what the compiler covers.
- **Prefer `just` commands** over raw `cargo` commands. The justfile handles sequencing, examples, and release steps correctly.
- **Prompt the user if `AGENTS.md` needs updating.** If your changes alter the pipeline, module layout, public API, supported types/stdlib modules, or conventions, tell the user: *"This change may require an update to AGENTS.md — would you like me to update it?"*

### Git Discipline

- **Do not run `git add` or `git commit` unless the user explicitly asks.** Stage and commit only on direct request.
- **When the user asks to commit**, review all staged/unstaged changes and prepare:
  - A **brief title** following conventional commits (`feat:`, `fix:`, `chore:`, etc.).
  - A **detailed description** summarizing what changed and why.
- **`plan/` is gitignored** — it's a local-only directory for each contributor's own working notes. Never try to commit it, and don't document its contents here.

---

## Architecture

Waspy is a single Rust library crate (`crate-type = ["cdylib", "rlib"]`) with a static documentation site:

| Component | Language | Location | Purpose |
|-----------|----------|----------|---------|
| **Compiler library** | Rust | `src/` | Parser, IR, codegen, optimizer, stdlib shims |
| **Command line** | Rust | `src/bin/waspy.rs` | The `waspy` binary: `build`, `check`, `run` over the public API, errors as `file:line:column: error:`; installed with `cargo install waspy` |
| **Wasmrun plugin** | Rust | `src/wasmrun.rs` | Optional `wasm-plugin` feature — integrates Waspy into wasmrun |
| **Examples** | Rust + Python | `examples/` | Runnable compiler drivers (`.rs`) + Python test inputs (`.py`) |
| **Website** | Eleventy + Tailwind CSS | `docs/` | Landing page, documentation, modules board, paper, and playground (GitHub Pages) |
| **Playground compiler** | Rust | `playground/` | wasm-bindgen wrapper exposing `compile`/`signatures` to the docs playground; builds waspy for wasm32 without Binaryen |
| **JavaScript loader** | JavaScript | `src/js/loader.js` | The host side of the JavaScript bridge, an ES module the same for every program: the value table, the `waspy_js` imports, export wrappers by signature, the event loop between JavaScript's turns (`waspy::js_loader()` returns it) |
| **Browser gate** | JavaScript | `tests/browser/` | Playwright runs the end-to-end programs in headless Chromium, each answer checked against Pyodide (`just browser-verify`) |

### Source Layout (`src/`)

```
src/
├── lib.rs                  # ★ Public API: compile_python_to_wasm[_with_options],
│                            #   compile_multiple_python_files*, compile_python_project*,
│                            #   get_python_*_metadata, type_to_string, js_loader
├── bin/waspy.rs            # The `waspy` command line: build, check, run (wasmtime, with -S http for a component)
├── wasmrun.rs              # [wasm-plugin feature] Wasmrun plugin: WaspyPlugin, WaspyBuilder,
│                            #   wasmrun_plugin_create() FFI export
├── core/                   # Core compiler primitives
│   ├── ast.rs              #   The syntax tree: Waspy's own nodes, by the names of Python's `ast` module, and their walk (`fold::Fold`), both written by the `nodes!` macro
│   ├── parser.rs           #   [Stage 1] Python → AST: `parse_syntax` (every parse in the compiler goes through it), and the syntax refused up front (`validate_supported`), where a generator expression may stand included
│   ├── parser/tree.rs      #   The parser crate's tree turned into `core::ast`, and its errors into `SyntaxError`: the only file that names `rustpython_parser`
│   ├── target.rs           #   PythonVersion and the target of the compilation under way (`current`), what a later version needs (`needs`), what a preview does not answer yet (`CHANGED`)
│   ├── version_checks.rs   #   `sys.version_info` checks decided for the target, on the AST (`resolve`)
│   ├── numbering.rs        #   The numbers in the names the compiler makes up, counted from 0 in each compilation (`next`, `Series`)
│   ├── config.rs           #   ProjectConfig, load_project_config(), is_config_file()
│   ├── options.rs          #   CompilerOptions, Verbosity
│   ├── data_files.rs       #   The data files of the compilation under way (CompilerOptions::data_files), kept for the module passes as the parser keeps its line table
│   ├── comments.rs         #   Comment recovery for the python.comments custom section
│   ├── unicode.rs          #   CPython's character classes, case mappings, and character names (compile-time folding)
│   ├── unicode_tables.rs   #   Generated by scripts/gen_unicode_tables.py from CPython; do not edit
│   └── errors.rs           #   WaspyError enum, ErrorLocation
├── ir/                     # [Stage 2-3] Intermediate representation
│   ├── types.rs            #   ★ IRModule, IRFunction, IRStatement, IRExpr, IRType, MemoryLayout
│   ├── converter.rs        #   lower_ast_to_ir() — AST → IR
│   ├── private_names.rs    #   `__x` in a class body to `_Class__x`, on the AST, as CPython compiles it
│   ├── imports.rs          #   Module bindings resolved on the AST before lowering: standard-library aliases, imports in a function or the main block (moved to module level, a marker left), importlib / __import__ with a constant name; module_dependencies
│   ├── decorators.rs       #   DecoratorRegistry: the built-in method kinds and decorators
│   ├── decorate.rs         #   User-written decorators, specialized per decorated function
│   ├── bases.rs            #   Classes a file derives from that other files define: recorded as written, borrowed while its passes run, given back after; `in_base_order` for the merge
│   ├── shared.rs           #   Names a file imports from the program's other files (`Defined`, `Imported`): signatures and classes, recorded by the file defining them
│   ├── dataclasses.rs      #   `@dataclass` methods, written from a class's own fields (hidden `<field>` class variables) and its bases'
│   ├── merge.rs            #   One file's module made ready to append to the program's: the standard library kept once (`reconcile`), a name two files define refused
│   ├── metaclasses.rs      #   Metaclasses, specialized per class they make
│   ├── generators.rs       #   Generators (functions and methods) to state classes (build_state_class); iterator consumption (for, comprehensions, zip)
│   ├── coroutines.rs       #   `async def` and `await`: each coroutine a state class (`__Coro_<f>`) built as a generator's, its awaits hoisted in CPython's order and expanded into suspensions over `_aw_next` / `_aw_throw` / `_aw_result`
│   ├── asyncio.rs          #   CPython 3.13's event loop, futures, tasks, and timeouts written in IR, specialized per result type (`asyncio.Task[int]`); promises and async exports in a module using the bridge
│   ├── asyncio_sync.rs     #   asyncio's locks, events, semaphores, queues, and timeout(), CPython 3.13's written in IR on ir::asyncio's runtime
│   ├── build.rs            #   Short IR builders the module passes write their code with (v, int, call, mcall, if_, ...)
│   ├── infer.rs            #   Types the IR shows before codegen, for passes that synthesize code
│   ├── partials.rs         #   functools.partial and cmp_to_key, as closures over the bound arguments
│   ├── program.rs          #   What the files of one program tell the module passes about each other (`flag`, `entries`), between the two lowerings of a multi-file program
│   ├── itertools.rs        #   itertools, each call a generator synthesized for it
│   ├── bytearray.rs        #   The `bytearray` builtin: a class over a list[int] (`data`), made when the program uses it; `<walk>` (live), `<view>` (its bytes), `<wrap>` (a slice), `<from>` variants, and `<assign_js>` for a typed array's assign_to()
│   ├── js_proxies.rs       #   `create_proxy` / `create_once_callable`: a wrapper per arity, kept alive in the `pyodide.ffi._Proxies` registry
│   ├── pyodide_http.rs     #   `pyodide.http.pyfetch` and its `FetchResponse`, Pyodide's `_pyfetch.py` written in IR over `fetch`
│   ├── collections/        #   namedtuple / NamedTuple, Counter, defaultdict, OrderedDict, deque, ChainMap, specialized per element type (spec.rs names them, ctor.rs types their calls), and UserDict, UserList, UserString, written for subclassing (user.rs)
│   ├── datetime/           #   timedelta, date, time, datetime, timezone (calendar.rs, classes.rs, time.rs, text.rs: strftime, ISO parsing, strptime)
│   ├── logging/            #   Loggers, handlers (and logging.handlers), Formatter (format.rs compiles each format), Filter, LogRecord, the module's state, dictConfig written out at compile time (config.rs), fileConfig written out from its file (file_config.rs, read with ini.rs, a port of the parts of configparser it uses)
│   ├── re/                 #   parse.rs (port of re/_parser.py), compile.rs (to a program), vm.rs (the backtracking matcher), classes.rs (Pattern, Match, per text kind), runtime.py (parse.rs and compile.rs again in the Python subset, for a pattern computed at run time)
│   ├── json.rs             #   JSONEncoder / JSONDecoder (and subclasses) as classes, cls= calls, super().default()'s TypeError
│   ├── context_managers.rs #   `with` desugared to __enter__/__exit__ calls
│   ├── dict_views.rs       #   `for` over .items()/.keys()/.values(): a dict walk in place (stepped by `__walk_next`), or the method's call on an instance whose class defines it; `may_change_collection`
│   ├── str_methods.rs      #   `str` methods written in IR over the ones codegen implements: `__str_*` helpers, added just before codegen (`with_str_helpers`) only when called; `translate`, `str.maketrans`, and `encode` to a one-byte encoding are written in Python (`PYTHON_HELPERS`)
│   ├── embedded.rs         #   Standard-library code written in the Python subset: `lower` a source through the front end (its constants in capitals folded in), `graft` its functions and classes into the module that calls them
│   ├── pystdlib.rs         #   Whole modules written in Python (`pystdlib/*.py`, `MODULES`), embedded on the AST ahead of the program (`embed`), renamed `__py_<module>_<name>`; template instances (`Instance`); argparse's Namespace and Enum classes written out; `display_name` for their classes
│   ├── pystdlib/           #   The modules' sources: stdlib (argparse, csv, pathlib, time, io, enum, copy, ...) and package shims (pydantic, fastapi, fastapi_testclient, httpx, requests, anthropic + anthropic_sync / anthropic_async)
│   ├── shims.rs            #   What packages do with the program's own code, written out from its syntax tree: pydantic models (`write_models`), FastAPI routes (`write_routes`)
│   ├── toplevel.rs         #   A module's top-level statements as run functions (`TOPLEVEL_FN_PREFIX`), placed in the module's order as `IRInitItem::Run`
│   ├── dynamic.rs          #   Dynamic values (`typing.Any`, mixed literals, untyped `json.loads()`): the `_Any` classes in `dynamic.py`, grafted when used; boxing and unboxing functions
│   ├── finalize.rs         #   Whole-module checks and rewrites (nested def lifting, keyword arguments, abstract classes, call-site defaults, a name read after its `del`)
│   └── entry_points.rs     #   detect_entry_points(), add_entry_point_to_module()
├── compiler/               # [Stage 4] IR → WASM (wasm-encoder)
│   ├── module.rs           #   compile_ir_module(): class layout (MRO, fields), globals, module init, assembly
│   ├── start.rs            #   The order top levels run in: each file's in source order, an imported module at its first import, a late start per module first imported in a function
│   ├── function.rs         #   Per-function codegen: statements, what follows each one (end_statement), the frame's prologue and exit (CompiledFunction)
│   ├── emit.rs             #   The body every code generator writes into: mirrors reference-holding locals on the root stack, one exit per function
│   ├── gc.rs               #   The allocator (a free list per block size), the root stack, the mark-and-sweep collector, the order finalizers run in
│   ├── expression.rs       #   Expression codegen
│   ├── equality.rs         #   Value equality, ordering, and hashing (==, <, in, sets, dict keys)
│   ├── operators.rs        #   Binary operators on non-numbers: sequence + and *, set and dict operators, set comparisons
│   ├── dunders.rs          #   Rewrites at codegen: special methods, method variants and keywords, views, optional receivers, logging calls
│   ├── asm.rs              #   A structured builder for runtime helpers written as code
│   ├── libm.rs             #   musl's libm, ported over asm.rs, for math
│   ├── stdlib/             #   Codegen for the stdlib functions: math, random, os, json, functools
│   ├── sets.rs             #   Sets laid out and probed as CPython's are (iteration order is CPython's)
│   ├── closures.rs         #   Types a lifted closure's untyped parameters and captured cells from its calls, and from a `Callable` parameter it is passed to
│   ├── exceptions.rs       #   Exceptions as objects: the builtin hierarchy, EXC_VALUE_GLOBAL, str/repr/args
│   ├── host.rs             #   The WASI preview 1 imports (print, input, argv, exit, file I/O, the clock and poll_oneoff)
│   ├── http.rs             #   Outgoing HTTP over `wasi:http` (WASI preview 2): the imports (`HttpImport`), the `__waspy_http` intrinsic's helper, `cabi_realloc` and `cabi_realloc_adapter` (whose blocks are pinned in `PINS`)
│   ├── component.rs        #   [wasi-http feature] A module importing `wasi:` interfaces made a component: WIT world, metadata, the preview 1 adapter
│   ├── wit/                #   WASI 0.2.12's WIT packages (from the `wasip2` crate), read by component.rs
│   ├── js.rs               #   The JavaScript bridge: the `waspy_js` imports, `JsProxy` operations as `__js_*` intrinsics, conversion at typed stores, export wrappers (`__jsx_*`) and the `waspy.exports` section
│   ├── runtime.rs          #   Runtime helpers, built only when called (ctx.helper(Helper::...))
│   ├── format.rs           #   The format spec mini-language and float rendering, as helpers
│   ├── float_parse.rs      #   float() of a string, correctly rounded, as helpers
│   ├── unicode.rs          #   The unicode tables in memory, and the helpers that read them
│   ├── validate.rs         #   Validates every generated module before it is returned
│   └── context.rs          #   CompilationContext, SCRATCH_LOCALS, held slots, the runtime globals, LocalInfo/FunctionInfo/ClassInfo
├── optimize/               # [Stage 5] WASM optimization
│   └── wasm.rs             #   optimize_wasm() — Binaryen
├── stdlib/                 # The stdlib allowlist and its constants (the functions are in compiler/stdlib/ and the ir/ module passes)
│   ├── mod.rs              #   is_stdlib_module(), get_stdlib_attributes() dispatch
│   ├── sys.rs  os.rs  math.rs  random.rs  json.rs  re.rs
│   └── datetime.rs  collections.rs  itertools.rs  functools.rs  logging.rs
├── analysis/               # Project/source analysis (non-codegen)
│   ├── imports.rs          #   Import analysis
│   ├── metadata.rs         #   FunctionSignature extraction
│   └── project.rs          #   Project structure analysis
├── js/
│   └── loader.js           #   The JavaScript side of a compiled module (`js_loader()`), included in the crate
└── utils/                  # Shared utilities
    ├── fs.rs               #   collect_compilable_python_files(), is_special_python_file()
    ├── logging.rs          #   log_debug!/log_verbose!/log_info!/log_warn! macros + init()
    └── paths.rs            #   Path helpers
```

### Key Architectural Patterns

- **A library with a thin command line.** The compiler is the library: the public functions in `src/lib.rs`. `src/bin/waspy.rs` (the `waspy` binary) only parses arguments, calls them, writes the module, and formats errors as `file:line:column: error: message`; `waspy run` hands the module to wasmtime (or `--runtime` / `WASPY_RUNTIME`). During development, `just compile …` recipes drive the examples, and `cargo run --bin waspy -- run app.py` the command line.
- **Single IR, two compile paths.** `compile_python_to_wasm*` compiles one source string; `compile_multiple_python_files*` / `compile_python_project*` merge several files into one `IRModule` (de-duplicating function names, merging memory layouts) before codegen.
- **Verbosity-gated logging.** Use the `log_debug!`, `log_verbose!`, `log_info!`, `log_warn!` macros (from `src/utils/logging.rs`), initialized via `utils::logging::init(verbosity)`. Output is gated by `Verbosity` (`Quiet`/`Normal`/`Verbose`/`Debug`).
- **Error handling is two-tier.** The public API returns `anyhow::Result` with `.context(...)`. The custom `thiserror` enum `WaspyError` (in `src/core/errors.rs`) carries structured, located compiler errors. The plugin path uses its own `CompilationError`/`CompilationResult` in `src/wasmrun.rs`.
- **Binaryen is a default feature.** `optimize` (on by default) gates the `binaryen` dependency and the real `optimize_wasm()`. Without it, `optimize_wasm()` returns its input unchanged, which is how `playground/` builds waspy for `wasm32-unknown-unknown`. Code in `src/` must compile with `--no-default-features` (CI lints it that way).
- **Components only where needed, behind `wasi-http`.** The default `wasi-http` feature brings `wit-component`, `wit-parser`, and the preview 1 adapter (pinned to an older release, so its WASI 0.2.6 imports run on newer runtimes). A module importing `wasi:http` is made a component after optimization (`lib.rs`'s `as_component_if_needed`); every other module stays the core module it was. Without the feature (the playground), a program making requests is refused.
- **Optional plugin via feature flag.** `wasmrun.rs` is gated behind `#[cfg(feature = "wasm-plugin")]`. Plugin metadata lives under `[package.metadata.wasm_plugin]` in `Cargo.toml`. The `wasmrun_plugin_create()` FFI symbol is the entry point wasmrun loads.

---

### The website (`docs/`)

An Eleventy 3 + Tailwind CSS v4 project, deployed to GitHub Pages under `/waspy/`.

```
docs/
├── package.json, package-lock.json   # npm dependencies (commit the lock file)
├── eleventy.config.js                # pathPrefix, Tailwind via PostCSS, esbuild bundles, markdown, filters
├── lib/                              # the shared markdown-it instance and Prism highlighting
└── src/                              # input; output goes to docs/_site/ (gitignored)
    ├── _data/                        # site.js (version read from Cargo.toml), docsNav.js, modules.json (the board), python.json (the Python versions it tracks), changelog.js (renders CHANGELOG.md)
    ├── _includes/                    # layouts/base.njk, layouts/docs.njk, partials (header, footer, icons)
    ├── assets/css/main.css           # the design system: theme tokens, components, utilities
    ├── assets/js/                    # main.js (every page), home.js
    ├── docs/                         # /docs/: getting started, library, subset, numbers, limitations, not supported, running, javascript, graphics, programs, changelog
    ├── modules/                      # the development board, a page per Python version, and its script
    ├── playground/                   # the playground page, playground.js (CodeMirror 6), examples.js, wasi.js, compiler/ (built)
    ├── paper/                        # the paper and waspy.pdf
    └── index.njk, 404.njk, redirects.njk
```

- **Colors are semantic tokens** (`bg-surface`, `text-ink-1`, `border-line`, `text-honey`, ...) defined in `main.css` that switch with `data-theme` on `<html>`, so a page needs no `dark:` variants. Reuse the components there (`glass`, `card-link`, `btn-primary`, `prose-waspy`, `code-window`, ...) rather than restyling.
- **Write root-relative URLs** (`/docs/`): Eleventy's HtmlBasePlugin adds the `/waspy/` prefix.
- **Browser scripts are bundled by esbuild** from the entry points listed in `eleventy.config.js`; a page loads its own through `scripts:` front matter.
- **A new documentation page** is a Markdown file in `docs/src/docs/` plus an entry in `docs/src/_data/docsNav.js`. Markdown there runs through Nunjucks first, so `{{ site.version }}` works and a literal `{{`, `{%`, or `{#` needs escaping.
- **Moving a page** means adding its old path to `docs/src/redirects.njk`.

## Tech Stack & Tooling

| Tool / Crate | Purpose | Notes |
|------|---------|-------|
| **Rust** | Compiler library | Edition 2021, MSRV 1.70 (CI uses 1.97) |
| **Cargo** | Build system | `cargo build --release` |
| **Just** | Task runner | `justfile` — run `just` for available commands |
| **rustpython-parser** | Python parsing | Produces the tree `core::parser::tree` turns into `core::ast` (Stage 1); named nowhere else |
| **wasm-encoder** | WASM codegen | Emits the binary (Stage 4) |
| **binaryen** | WASM optimization | Native dependency; needs a C/C++ toolchain to build. Behind the default `optimize` feature |
| **wasm-bindgen** | Playground JS glue | Only in `playground/`, pinned exactly (`=0.2.x`) to match the CLI in CI |
| **Eleventy** | Website generator | `docs/`: Nunjucks layouts, Markdown documentation, data files |
| **Tailwind CSS** | Website styles | v4 through PostCSS; tokens and components in `docs/src/assets/css/main.css` |
| **esbuild** | Website scripts | Bundles the browser scripts, CodeMirror 6 in the playground included |
| **Playwright** | Browser gate | `tests/browser/`, pinned exactly; drives headless Chromium |
| **Pyodide** | Browser reference | `tests/browser/`, pinned exactly (Python 3.13); the reference the web cards are held to |
| **anyhow** | Error context | Public API return type |
| **thiserror** | Structured errors | `WaspyError` in `src/core/errors.rs`, `CompilationError` in plugin |
| **chrono** | Date/time | Used by the legacy helpers in `src/stdlib/datetime.rs`; the `datetime` module itself is IR (`src/ir/datetime/`) |
| **regex** | Regex | Compile-time folding of constant `re.sub` calls (`stdlib::re::fold_sub`); matching at run time is `src/ir/re/` |
| **unicode_names2** | Character names | `\N{name}` in `re` patterns (`core::unicode::lookup_name`), filtered to CPython 3.13's Unicode 15.1 by the generated `NAMED` table |
| **libm** (dev) | Reference math | What the `math` port (`compiler/libm.rs`) is checked against, bit for bit |
| **serde** / **serde_json** | Serialization | Plugin metadata (`wasm-plugin` feature); serde is also a dev-dependency, for the harness's `JSON.parse` with key order kept |
| **log** | Logging facade | Wrapped by `utils/logging.rs` macros |
| **wit-component** / **wit-parser** | Components | `wasi-http` feature: a program making HTTP requests made a component (`compiler/component.rs`) |
| **wasi-preview1-component-adapter-provider** | Preview 1 adapter | Pinned `=40.0.0`: serves a component's `wasi_snapshot_preview1` imports through preview 2 |
| **clippy** | Linting | Enforced: `-D warnings` (zero-warnings policy); see `clippy.toml` |
| **cargo fmt** | Formatting | See `rustfmt.toml` |

---

## Build & Development

### Quick Commands

```sh
just build           # cargo build --release
just build-examples  # cargo build --examples
just test            # cargo test --all-features
just test-gc-stress  # the same tests with a collection at every statement and freed memory overwritten
cargo test --test integration_http  # programs making HTTP requests, as components under wasmtime -S http
just format          # cargo fmt --all
just format-check    # cargo fmt --all -- --check
just lint            # cargo clippy --all-targets --all-features -- -D warnings
just lint-fix        # clippy --fix where possible
just ci              # format-check → lint → test → board-check (mirrors GitHub Actions)
just board-check     # every done feature on the board (docs/src/_data/modules.json) is backed by a passing test in tests/integration/board.rs
just browser-verify  # the end-to-end programs in headless Chromium, each answer checked against Pyodide (tests/browser/)
just cpython-check   # the recorded programs on each CPython 3.13 or later on the PATH (or the ones named), reporting answers that are not the recorded ones
just dev             # format → format-check → lint → build → test
just docs-rs         # cargo doc --all-features --no-deps --open
just docs-check      # rustdoc with -D warnings
just docs            # serve the website with live reload at localhost:8000/waspy/ (npm ci on first run)
just docs-build      # build the website into docs/_site/, as CI does
just playground      # build waspy to wasm32 into docs/src/playground/compiler/ (needs wasm32 target + pinned wasm-bindgen CLI)
just playground-verify  # compile every playground example with that build, check against CPython
just playground-serve   # build, then serve the website at localhost:8000/waspy/
just playground-lint    # fmt + clippy for the playground crate (wasm32)
just notebook        # open tests/notebook/stdlib-lessons.ipynb, the standard-library talk, in Jupyter + RISE (installed into target/notebook-venv)
just notebook-test   # run every notebook cell headless, failing on a cell that raises
just notebook-slides # build a static reveal.js copy of the talk into target/notebook/
just clean           # cargo clean + remove examples/output and docs/_site
```

### Compiling Python (development)

Compilation runs through the `waspy` binary or the example drivers:

```sh
cargo run --bin waspy -- check app.py              # report what the compiler refuses, file:line:column
cargo run --bin waspy -- run app.py arg1           # compile, then run under wasmtime
cargo run --bin waspy -- run --python 3.14 app.py  # compile for another version of Python (3.13 is the default)
just compile examples/typed_demo.py                 # advanced_compiler driver
just optimize examples/typed_demo.py                # compile + show size metadata
just compile-multi out.wasm file1.py file2.py       # merge files into one module
just compile-project examples/calculator_project    # compile a project directory
just run-typed-demo                                  # type system demo
just examples                                        # run the full example suite
```

### Building from Source

```sh
cargo build --release                # Library build
cargo build --all-features           # Include the wasm-plugin feature
cargo build --examples               # Build example drivers
cargo test                           # Run tests
cargo test test_name                 # Run a specific test
cargo run --example advanced_compiler examples/typed_demo.py
```

---

## Library API Reference

The public surface lives in `src/lib.rs`:

```rust
// Single-source compilation
compile_python_to_wasm(source: &str) -> Result<Vec<u8>>
compile_python_to_wasm_with_options(source: &str, opts: &CompilerOptions) -> Result<Vec<u8>>

// Entry-file compilation with user-module resolution (imports of sibling
// .py files are resolved from disk, transitively, each compiled once)
compile_python_file<P: AsRef<Path>>(path: P, optimize: bool) -> Result<Vec<u8>>
compile_python_file_with_options<P>(path, opts: &CompilerOptions) -> Result<Vec<u8>>

// Multi-file compilation (merged into one module)
compile_multiple_python_files(sources: &[(&str, &str)], optimize: bool) -> Result<Vec<u8>>
compile_multiple_python_files_with_options(sources, opts) -> Result<Vec<u8>>
compile_multiple_python_files_with_config(sources, optimize, config: &ProjectConfig) -> Result<Vec<u8>>

// Project-directory compilation
compile_python_project<P: AsRef<Path>>(dir: P, optimize: bool) -> Result<Vec<u8>>
compile_python_project_with_options<P>(dir, opts) -> Result<Vec<u8>>

// Metadata (no codegen)
get_python_file_metadata(source) -> Result<Vec<FunctionSignature>>
get_python_project_metadata<P>(dir) -> Result<Vec<(String, Vec<FunctionSignature>)>>

// Helpers
type_to_string(ir_type: &IRType) -> String
PythonVersion::{Py313, Py314, Py315}   // CompilerOptions::target_version, or parsed: "3.14".parse()
js_loader() -> &'static str   // the ES module that instantiates a compiled module in JavaScript

// A program that makes HTTP requests (`requests`, `anthropic.Anthropic`) comes
// back from every compile_* function as a component (bytes 4..8 are
// 0d 00 01 00), to run with `wasmtime run -S http`; anything else is a core module.
```

---

## Testing

- **`tests/`** holds the suite, each file its own test target declared in `Cargo.toml`. `tests/utils/harness.rs` is the shared harness (`try_compile`, `instantiate`, `call_i32`, `call_str`, ...): it compiles a source string, instantiates the module under `wasmi`, and calls an export, so a test asserts a **runtime result** rather than a successful compilation.
  - `unit/basics.rs`: operators, conversions, integer width.
  - `unit/errors.rs`: located errors and what must be refused.
  - `unit/memory_safety.rs`: growth, aliasing, checked indexing, validation.
  - `unit/miscompiles.rs`: regressions for constructs that once compiled "successfully" and answered wrong. **This is where a silent-miscompile fix goes.**
  - `unit/reclamation.rs`: memory reclamation. Finalizer order compared with CPython's output line for line, `del` of a name and what is refused around it, and loops long enough to collect many times over, asserting the module's page count stays where a few rounds left it.
  - `unit/language.rs`: nested functions and `nonlocal`, star parameters, and class objects, with the cases around them that must be refused rather than answered wrong.
  - `unit/coroutines.rs`: `async def`, `await`, and `asyncio` at run time, each program's output compared with CPython's (the order tasks interleave in included), on the harness's virtual clock.
  - `unit/bridge.rs`: the JavaScript bridge against the harness's in-process JavaScript (`Host::js`): reads, writes, calls, and conversions, what is refused at compile time and at run time, handles given back as the collector frees their proxies, and export wrappers (promises, async exports, and modules loaded by name are the board's `async_await` and `runtime_features` tests).
  - `unit/stdlib.rs`: the standard library at run time, mostly whole programs (`prints` / `streams` compare a `__main__` block's stdout and stderr with CPython's); the `math` port is checked bit for bit against the `libm` crate.
  - `unit/dynamic.rs`: dynamic values (`typing.Any`, mixed literals, untyped `json.loads()`, untyped parameters typed from their calls).
  - `unit/targets.rs`: one source compiled for each version of Python, its answers compared with that version's CPython, and what a version does not have refused with the version that does.
  - `unit/reproducible.rs`: each program compiled several times over in one process, to the same bytes or the same error (critical rule 10).
  - `unit/packages.rs`: the package shims (`pydantic`, `fastapi`, `httpx`, `anthropic`). Expected values are the real packages' answers for the same source under CPython 3.13 (pydantic 2.14, FastAPI 0.163, httpx 0.28; installed in a scratch venv to produce them, never a dependency).
  - `integration/cli.rs`: the `waspy` binary as a user runs it (`CARGO_BIN_EXE_waspy`).
  - `integration/http.rs`: `requests` and the synchronous Anthropic client compiled to components and run with `wasmtime run -S http` against a server the test starts on 127.0.0.1 (wasmi cannot run components). A missing wasmtime skips it, unless `WASPY_REQUIRE_WASMTIME` is set, as CI's runtime job sets it.
  - `integration/examples.rs`, `integration/coverage.rs`: every `examples/*.py` compiled, instantiated, and asserted; `integration/wasmrun_plugin.rs` does the same through the plugin (needs `--features wasm-plugin`).
  - `integration/board.rs`: one test per feature on the development board (`docs/src/_data/modules.json`), in modules named for the cards the tests were first written for (the cards are categories now, and a test id stays put when a feature moves between them). Each feature names its test with a `"test": "module::name"` field. A done feature's test must pass; an open feature may have one, marked `#[ignore]`, asserting the answer it will give once it lands. `just board-check` (`scripts/board_check.mjs`) fails when a done feature names no passing test, an open feature's test passes, a test backs no feature, a card has no section, or a later Python version's item has no `change` or `ref`, so **moving a feature on the board means adding or un-ignoring its test in the same change**, and adding a feature means adding its test.
- **Every expected value is what CPython answers for the same source.** Run the Python first and assert its answer, so a failure means a divergence from the reference implementation rather than a change in what the compiler happens to do. Do not assert what the compiler currently does.
- **Unit tests may also live inline** as `#[cfg(test)]` modules alongside source (`src/stdlib/re.rs`, `src/utils/logging.rs`) when they cover something with no Python-level surface.
- **The interpreter is built optimized.** `Cargo.toml` sets `opt-level = 3` for `wasmi` in the dev profile, since the suite's time is spent running compiled modules in it; a test that runs a long program (the `re` fixture) depends on that.
- **Examples double as functional tests.** `just verify-examples` compiles every bundled example, and depends on `just verify-runtime`, which runs the end-to-end programs under Node and the `wasmtime` CLI (both optimization levels) against checker suffixes in `tests/fixtures/runtime/`.
- Always run `cargo test --all-features` before committing.
- **The standard-library talk** (`tests/notebook/stdlib-lessons.ipynb`) is a notebook of RISE slides (each cell's `slideshow.slide_type`: a finding's `slide`, its demo as a `subslide`, the long explanation as `notes`). Its demos run programs under CPython 3.13 and through Waspy side by side, via its helper `tests/notebook/lab.py` (the `%%compare` and `%%cpython` cell magics, over the `advanced_compiler` example and `wasmtime`). It is documentation, not a gate: a cell showing a difference is expected where the notebook describes one. Commit it without outputs (`jupyter nbconvert --clear-output --inplace`), and check it with `just notebook-test` after changing what it demonstrates.
- **The playground examples are checked too.** `docs/src/playground/examples.js` holds the examples the page ships; `just playground-verify` (`scripts/verify_playground.mjs`) compiles each with the wasm32 build, calls the functions listed in the script, and requires CPython's answer. Adding an example means adding its calls there, and an example must avoid constructs the compiler refuses (except the one meant to show a refusal). The page runs a `__main__` block on a fresh instance, and a program importing `js` through the loader, drawing in a stage under it; such an example is only compiled by `playground-verify`, and the browser gate, which reads the web examples from `examples.js`, runs it against Pyodide.
- CI runs tests on `stable` and enforces zero clippy warnings on Rust 1.97: `cargo clippy --all-targets --all-features -- -D warnings`. There are six named gates: the test binaries, the same binaries under `WASPY_GC_STRESS` (below), the board check, the runtime verification above, the HTTP programs under wasmtime (`integration_http` with `WASPY_REQUIRE_WASMTIME`, in the runtime job), and the browser gate (below).
- **The weekly CPython check.** `.github/workflows/cpython.yml` runs `scripts/cpython_check.py` every Monday (and by hand, never on a pull request) on CPython 3.13 to the next pre-release. It runs the whole programs with recorded answers, `tests/fixtures/runtime/` (arguments and exit statuses in `commands.json`, which `examples/verify_runtime.rs` reads too) and `tests/fixtures/re/runtime_patterns.py`, and reports what a version answers differently. A version whose answer differs has its own output recorded beside 3.13's (`runtime_patterns.3.14.out`); a difference Waspy does not answer yet is listed in `tests/fixtures/cpython_differences.json`, whose `stable` versions are the only ones a difference fails.
- **The browser gate.** `just browser-verify` (`tests/browser/verify.mjs`) runs the programs in the runtime manifest (which names the Python each was compiled from) in headless Chromium through the loader (`src/js/loader.js`) and `docs/src/playground/wasi.js`, and checks every answer against Pyodide running the same source in the same page (through `callPromising`, so a program's `asyncio.run` works there). Pyodide is the reference for the web cards, whose Python API is Pyodide's surface (`js`, `pyodide.ffi`, `pyodide.http`), so a web feature's program joins this gate: a program that imports `js` goes in `WEB_COMMANDS` (`examples/verify_runtime.rs`), the manifest's `web` list, which only this gate runs. Playwright and Pyodide are pinned in `tests/browser/package.json` (commit its lock file, never `node_modules`), and a request off loopback fails the run.
- **The suite also runs under collector stress.** `WASPY_GC_STRESS` is read when a program is compiled, so `just test-gc-stress` runs every test unchanged with a collection at every statement and freed memory overwritten. A test that loops thousands of times to measure memory, or whose answer depends on when a collection happens to run (a cycle's finalizer), checks the variable and does a small run or steps aside (`stressed()` in `unit/reclamation.rs` and in the board's `memory` module).
- Harness helpers worth knowing: `dedent` (write a test's Python indented in a raw string), `call_i32_traps` (assert a call traps, how a fault CPython raises for and nothing here catches surfaces), `run_main(source, stdin, args)` (run a program's `__main__` block as a WASI command and get its stdout, stderr, and exit code, to compare with CPython's), and `run_main_on(source, host)` (the same on a `Host` you set up, handing back the host as the program left it: its files, and with `Host::clock_ns` a fixed clock and `Host::mtimes` the files' modification times, so a test can compare with CPython run on the same files and a patched `time.time`). `Host::monotonic_ns` is a virtual monotonic clock that `poll_oneoff` advances instead of sleeping, so an `asyncio` program's timers run at once and in order.
- **The harness is a WASI host.** `Host` (`tests/utils/harness.rs`) implements the preview 1 functions a module may import, with stdin, argv, and captured output; `link_host` registers them. Its file system is in memory (`Host::files`): one preopened directory `.` at fd 3, files from fd 4, a directory being a prefix of a file's name (opened with `O_DIRECTORY` for `fd_readdir`), so `open()` tests need no disk, and `instantiate_with_host_fs` / `call_host_fs_i32` keep the files across calls on one instance. A new WASI import means implementing it here, in `docs/src/playground/wasi.js` (which `scripts/verify_runtime_node.mjs` also uses), and checking it under the `wasmtime` CLI.
- **The harness is a JavaScript host too.** `link_js` registers every `waspy_js` import over `JsWorld` (`Host::js`): a value table of `Js` values (numbers, strings, arrays, objects with an optional callable, iterators, errors, promises, modules), a few globals (`Math`, `JSON`, `Object`, `Array`, `Promise`, ...), and `modules`, other instances a program loads by name. `drive_until(store, instance, token)` runs the module's event loop through `__waspy_drive` / `__waspy_settle` until an async export's Promise settles, as the loader does between JavaScript's turns. Host objects (`tests/utils/graphics.rs`, behind the `HostObject` trait) model the browser's graphics: typed arrays, `ImageData`, a canvas's 2D context (which rasterizes rectangles on a real bitmap and refuses to read back what it does not), a WebGL context, and `performance`, with animation frames run on the harness's clock. A test that instantiates a module using the bridge itself calls `start_bridge` for its first-use start. A new `waspy_js` import means implementing it here and in `src/js/loader.js`, and adding it to `JsImport::ALL`.

---

## Code Conventions

### Rust

- Standard Rust naming: `snake_case` for functions/variables, `PascalCase` for types.
- Public APIs get rustdoc comments (`///`) documenting Arguments, Returns, and Errors — match the existing style in `src/lib.rs`.
- The public API returns `anyhow::Result` with `.context("...")`. Structured compiler errors use `WaspyError` (`thiserror`) in `src/core/errors.rs` — add new variants there, include `ErrorLocation` where possible.
- Use the logging macros (`log_debug!`, `log_verbose!`, `log_info!`, `log_warn!`) for diagnostic output — never bare `println!` in library code (the metadata path is the only existing exception).
- Keep `#[allow(dead_code)]` annotated with a `// TODO:` comment explaining the plan (see `src/compiler/context.rs`).
- All memory operations in codegen must use offsets from `MemoryLayout` and stay within the scratch-local budget (`SCRATCH_LOCALS`). A value that must outlive a nested `emit_expr` goes in a held slot (critical rule 4).

### Commit Messages

Follow conventional commits (matches the existing history):

```
feat: description          # New feature
fix: description           # Bug fix
chore: description         # Maintenance, deps, CI
docs: description          # Documentation only
refactor: description      # Code restructuring
test: description          # Adding/fixing tests
```

### Branching

- `main` — stable release branch.
- `feature/*` — feature branches (per `CONTRIBUTING.md`).
- `fix/*` — bug fix branches.
- `docs/*` — documentation branches.
- PRs are reviewed and merged by maintainers.

---

## Versioning & Release

- Version source of truth: `Cargo.toml` (`version = "X.Y.Z"`).
- Follow [Semantic Versioning](https://semver.org/).
- `just prepare-release` runs format → lint → build → test → `cargo publish --dry-run`.
- `just publish` publishes to crates.io and then `just github-release` tags and creates the GitHub release.
- Keep `CHANGELOG.md` updated with every meaningful change.
- **On release, retag the docs modules board.** Replace every `"upcoming"` version tag in `docs/src/_data/modules.json` for features shipping in the release with the new version number (see the housekeeping rule above; the board never names an unreleased version).

---

## Important Files to Know

| File | Why It Matters |
|------|----------------|
| `Cargo.toml` | Version, dependencies, features, plugin metadata — start here |
| `src/lib.rs` | The entire public API and the pipeline orchestration |
| `src/ir/types.rs` | `IRType`, `IRModule`, `MemoryLayout` — the IR contract |
| `src/ir/imports.rs` | Module bindings resolved on the AST: aliases, imports in functions, importlib with a constant name |
| `src/ir/converter.rs` | AST → IR lowering; the decorator allowlist and `@singledispatch`/`@total_ordering` lowering; the module pass order (end of `lower_ast_to_ir`) |
| `src/ir/decorate.rs`, `src/ir/metaclasses.rs` | User decorators and metaclasses, specialized at compile time; `is_internal_function` |
| `src/compiler/host.rs` | The WASI imports, including file I/O and `poll_oneoff` |
| `src/ir/coroutines.rs`, `src/ir/asyncio.rs` | `async def` / `await` lowered onto state classes, and `asyncio` written in IR |
| `src/compiler/js.rs`, `src/js/loader.js` | The JavaScript bridge, both sides |
| `src/compiler/runtime.rs` | The runtime helpers (`Helper`), built only when a program calls them |
| `src/compiler/module.rs` | Top-level WASM codegen entry (`compile_ir_module`) |
| `src/compiler/start.rs` | The order the program's top levels run in, and the late starts |
| `src/compiler/gc.rs` | The allocator, the root stack, the collector, and finalizers; the runtime's globals from `HEAP_BASE_GLOBAL` up |
| `src/compiler/emit.rs` | `emit::Function`, which every code generator writes into: mirrors reference-holding locals, counts runtime calls, routes `return` to the function's one exit |
| `src/compiler/context.rs` | `CompilationContext`, `SCRATCH_LOCALS` budget, held slots, the runtime globals, the MRO (`c3_linearization`) and `check_class_store` |
| `src/optimize/wasm.rs` | Binaryen optimization pass |
| `src/core/parser.rs` | Python parsing: `parse_syntax`, and the syntax refused up front |
| `src/core/ast.rs`, `src/core/parser/tree.rs` | The compiler's own syntax tree, and the parser crate's turned into it |
| `src/core/target.rs`, `src/core/version_checks.rs` | The version of Python compiled for, and `sys.version_info` checks decided for it |
| `src/core/numbering.rs` | The numbers in the names the compiler makes up, per compilation |
| `src/core/options.rs` | `CompilerOptions` (among its fields `data_files`, the files a program reads when it is compiled, and `target_version`), `Verbosity` |
| `src/core/errors.rs` | `WaspyError` (structured errors) |
| `src/stdlib/mod.rs` | stdlib module allowlist + attribute dispatch |
| `src/compiler/dunders.rs` | The codegen-time rewrites: special methods, method variants and keywords, views, optional receivers, logging calls |
| `src/ir/build.rs` | The IR builders every module pass writes with |
| `src/wasmrun.rs` | Wasmrun plugin integration (`wasm-plugin` feature) |
| `src/bin/waspy.rs` | The command line |
| `src/ir/pystdlib.rs`, `src/ir/pystdlib/` | Modules written in Python, embedded on the AST, and their template instances |
| `src/ir/shims.rs` | pydantic models and FastAPI routes written out from the program |
| `src/compiler/http.rs`, `src/compiler/component.rs` | Outgoing HTTP over `wasi:http`, and making such a module a component |
| `justfile` | All development task commands |
| `tests/browser/` | The browser gate: Playwright and Pyodide, pinned |
| `CHANGELOG.md` | Keep updated with every change |
| `CONTRIBUTING.md` | Contributor workflow and standards |

---

## Common Tasks for Agents

### Adding support for a new Python language feature

1. Confirm `core::ast` has the node you need, and `rustpython-parser` produces it (Stage 1, usually no change here).
2. Lower it in `src/ir/converter.rs` into the appropriate `IRStatement`/`IRExpr` (add a variant in `src/ir/types.rs` if needed). Prefer desugaring into constructs that already compile, as `assert` (an `If` that raises `AssertionError`) and `del x[i]` (a `__delitem__` / `__delslice__` method call, `DEL_ITEM_METHOD` / `DEL_SLICE_METHOD`) and `del name` (a call of the `DEL_NAME_FN` intrinsic) do. A new variant has to be handled by every IR walker, and several of them have wildcard arms that would skip it silently: `rename_vars` (converter), `collect_free_names` and `visit_expr` (`finalize.rs`), `for_each_child` and `expr_has_float` (`generators.rs`), `scan_expr_locals` and `infer_value_type` (`compiler/function.rs`), `scan_expr_calls`, `expr_uses_open` and `infer_field_value_type` (`compiler/module.rs`), and `infer_key_body` and `key_needs_param_type` (`compiler/expression.rs`); a new statement that binds names also needs `walk_targets` (`ir/decorate.rs`), which the decorator and metaclass passes rename through. `IRExpr::Conditional` is the most recent example to copy.
3. Implement codegen in `src/compiler/` (`expression.rs` / `function.rs`), using `CompilationContext` and `MemoryLayout`. If the expression opens a WASM block or loop around nested emission, bracket that emission with `ctx.enter_expr_blocks(n)` / `ctx.exit_expr_blocks(n)` (see the gotcha on raising inside expressions). If the construct holds a reference from one statement to the next, as a loop holds what it walks, keep it in a named local the scan reserves, typed as a reference, not in a scratch or held slot (critical rule 9).
4. If it introduces a new type, add an `IRType` variant and handle it in the converter, the compiler, **and** `type_to_string()` in `src/lib.rs`.
5. Add an example `.py` under `examples/` and verify with `just compile examples/<file>.py`.
6. Add tests; run `just dev`.
7. Update the documentation pages' subset and limitations (`docs/src/docs/`), the modules board, and `CHANGELOG.md`.

### Adding a new IR type

1. Add the variant to `IRType` in `src/ir/types.rs`.
2. Produce it in `src/ir/converter.rs` (type inference / annotations).
3. Handle it in codegen (`src/compiler/`) — value representation, memory layout, WASM value type mapping.
4. Add a `type_to_string()` arm in `src/lib.rs` (the compiler won't build without it — the match is exhaustive).

### Adding a new stdlib module

1. Create `src/stdlib/<module>.rs` exposing `get_attribute()` (its constants), following the existing modules.
2. Register it in `src/stdlib/mod.rs`: add to `is_stdlib_module()` and the `get_stdlib_attributes()` dispatch.
3. Implement its functions either as codegen in `src/compiler/stdlib/` (answer `None` for what is not implemented, and the call site refuses it), or as a module pass under `src/ir/` that writes CPython's classes and functions out in IR (see the gotcha "Standard-library modules written in IR follow one shape"), or, simplest for a module CPython writes in Python, as source in the subset under `src/ir/pystdlib/` added to `ir::pystdlib::MODULES` (then steps 1 and 2 are not needed: `is_stdlib_module_path` reads that table). Place a new pass by rule 8.
4. Add tests in `tests/unit/stdlib.rs` whose expected output is CPython 3.13's, and a board test per feature.

### Adding a decorator or a builtin function

1. Decide first whether it changes what the program *computes*. If it does, it must be implemented or refused; there is no third option (see critical rule 7).
2. A decorator: add the name to `classify_function_decorator` in `src/ir/converter.rs` (module-level functions), to the class-decorator loop in `process_class_definition`, and/or to the match in `ir::decorators::method_kind` (methods), depending on where it can appear. `FunctionDecorator::Inert` is for one with no observable effect; anything else needs a lowering. A decorator the program defines itself goes through `ir::decorate` instead (`FunctionDecorator::User`), so a new shape of user decorator is taught there.
3. A builtin: lower it in `src/ir/converter.rs` if it desugars (like `bool()` or the empty collection constructors), otherwise add an arm to the builtin match in the `FunctionCall` case of `src/compiler/expression.rs`. The `_ =>` arm at the end reports an error, so a name you don't add is refused, which is the intended default.
4. Keep the stack balanced on the refusal path: drop each argument (twice for a string/bytes pair) and push a placeholder of the right shape before calling `ctx.report`, so the module still validates and one run reports every offending call.
5. Add a regression test asserting the *runtime result* against CPython's answer for the same source, in `tests/unit/miscompiles.rs`, plus an example if it is user-facing.

### Adding a construct that compares, hashes, or stores values

1. Equality or ordering between values: call `crate::compiler::equality::{eq_unsupported, order_unsupported}` and refuse on `Some`, then `emit_values_eq` / `emit_values_order` with the values in held slots.
2. A new container that searches or hashes: go through `emit_slot_eq_needle` and `emit_set_hash`, and check `hash_unsupported` for keys and members.
3. A new literal or runtime-built object: allocate with `__alloc` per evaluation (see `emit_literal_block`), never at a compile-time address. The block comes zeroed, and stays on the root stack until its statement ends, which covers the time it takes to store it somewhere that keeps it.
4. A new place a value is stored into a typed slot (an argument, a field, a return, a collection element, a local): call `ctx.check_class_store(&value_type, &slot_type, what)` once the value is emitted, so an instance of an unrelated class is refused instead of dispatched as the slot's class, and `ctx.check_untyped_store` where the slot may be untyped (see the untyped-place gotcha). A scalar of another kind than the slot (an int where a str is) is refused by `check_scalar_store` (`src/compiler/expression.rs`), and an int or bool where a float is, or a bool where an int is, by `check_widening` in `emit_expr`, which every emission with an expected type already passes through. A type inferred for a place that holds instances takes their nearest common base (`ctx.common_base`, or `common_class_base` before classes are registered), never the first instance's class.
5. Test with recursion and with a second call of the same function, not just one call, since sharing across calls and activations is the failure mode.
6. A construct that takes an element out of a collection, or moves its elements to a new block, zeroes the slots left behind (`emit_zero_vacated`): the collector reads a collection's whole block, unused capacity included, so a reference left past the length keeps its object alive. One that lets go of several elements of a list at once pushes them first, last to first (`emit_dropped_in_order`), which is the order their finalizers run in. Then run `just test-gc-stress`.

### Adding a compiler option

1. Add the field to `CompilerOptions` in `src/core/options.rs` (and update `Default`). A struct literal that lists every field stops compiling, so the crate's own examples, doc examples, and tests build options with `..CompilerOptions::default()`; keep it that way (where a literal names every field, `#[allow(clippy::needless_update)]` keeps clippy quiet about it), and note the break in `CHANGELOG.md`.
2. Thread it through the relevant `*_with_options` functions in `src/lib.rs`.
3. Honor it in the appropriate stage (e.g. codegen or optimize).
4. Add tests.

### Adding what a later version of Python added or changed

1. Find the version that has it on the board (`docs/src/_data/modules.json`, `"python": "3.14"`) and run that version's CPython for the expected answers.
2. In Python source (`src/ir/pystdlib/`), put it under `if sys.version_info >= (3, 14):` (with `import sys` at the top of the module), as typeshed does (`operator.py`'s `is_none`). A name defined so is refused for an earlier target by itself, with the hint to compile with `--python 3.14`.
3. In Rust, ask `core::target::current() >= PythonVersion::Py314` (`src/ir/re/vm.rs`'s `\B`), and refuse what an earlier target does not have with `core::target::needs(what, version)`.
4. What a version *changed* and Waspy does not answer its way yet has an entry in `CHANGED` (`src/core/target.rs`), which the preview warning lists; take the entry out in the change that implements it. What a version *added* needs none, since it is refused.
5. Test it in `tests/unit/targets.rs` for the versions on both sides of the change, and mark the board's item done with its test.

### Adding a new error variant

1. Add the variant to `WaspyError` in `src/core/errors.rs` with a `#[error("...")]` message.
2. Include `ErrorLocation` (file/line/column/function) where the information is available.
3. Surface it through the `anyhow` chain with `.context(...)` at the call site.

### Working on the wasmrun plugin

1. Plugin code is in `src/wasmrun.rs`, gated behind the `wasm-plugin` feature.
2. Build/test it with `--all-features` (or `--features wasm-plugin`).
3. Keep `[package.metadata.wasm_plugin]` in `Cargo.toml` in sync with the plugin's declared capabilities/extensions/entry files.
4. The `wasmrun_plugin_create()` `#[no_mangle]` export is the ABI boundary — don't change its signature without coordinating with wasmrun.

---

## Gotchas & Pitfalls

- **A program is compiled for one version of Python.** `CompilerOptions::target_version` (`--python`) is 3.13 unless it is given, for all of 1.x; 3.14 and 3.15 are previews, which warn with what they do not answer yet. The target is never guessed from a project's files. Each public function that takes `CompilerOptions` opens `core::target::scope` and `core::numbering::scope` for the compilation on its thread, itself or through the one it calls, and a new one has to as well.
- **Every parse goes through `core::parser::parse_syntax`.** It decides the `sys.version_info` checks, so a source parsed any other way would keep both branches. The nodes after it are `core::ast`'s: a new node is a line in `nodes!` and its conversion in `core::parser::tree`. `rustpython_parser` is named in that file only, which is what lets the parser be replaced.
- **The command line holds no compiler logic.** `src/bin/waspy.rs` calls the public API and formats what it answers; a new behavior goes in the library (and its error, with a location, in the compiler), never in the binary. Don't add other `main`-style code to `src/`.
- **Modules written in Python are embedded on the syntax tree.** `ir::pystdlib::embed` runs after `ir::imports` and before lowering: each module the program imports (and each one those import) is parsed from `src/ir/pystdlib/`, its top-level names renamed `__py_<module>_<name>` (an `async def` and a quoted annotation included), its imports of other embedded modules dropped, and the program's reads (`m.name`, `from m import name`) renamed to match, so `is_internal_function` keeps them out of exports and `ir::merge` keeps one copy across files. A function, class, or method of one whose parameters are untyped is a template: code generation reports `PENDING_INSTANCE` with the instance it needs, and `compile_ir_module` compiles again with it, until none is missing. `anthropic` is assembled from `anthropic.py` plus `anthropic_sync.py` (over `requests`), or plus `anthropic_async.py` (over `httpx`) for a program that names `AsyncAnthropic`, since importing `httpx` makes a program use the JavaScript bridge.
- **A package's shape over the program's own code is written as source.** `ir::shims` reads the program's syntax tree for what a package would inspect when it runs: a class deriving from pydantic's `BaseModel` becomes a plain class with a keyword constructor, `repr`, `==`, `model_dump`, `model_dump_json`, and a `__py_pydantic_v_<Model>` validator from its annotations; `@app.get(...)`-style decorators on a FastAPI application are removed and one `__py_fastapi__routes` function matches a request to its route and reads its parameters by annotation. Their messages are the real packages' (pydantic 2.14, FastAPI 0.163), checked against them; a shape they do not cover (validators, `Field()`, `APIRouter`, `Depends`) is refused by name.
- **Top-level statements run where they stand.** In the entry module, a loop, call, `if`, `try`, `with`, augmented assignment, or other statement at module level is lowered to a run function (`ir::toplevel`, `TOPLEVEL_FN_PREFIX`) placed between the definitions as `IRInitItem::Run`, and `compiler::start` writes it into the module's start; a read of a name defined after the statement is refused, as CPython would raise `NameError`.
- **A dynamic value is an `_Any` instance.** Where static types run out (`typing.Any`, a literal mixing types, `json.loads()` with no declared type, an untyped parameter whose calls disagree), a value is boxed into the runtime written in `src/ir/dynamic.py` (one subclass per kind), grafted only into a program that needs it (the module is compiled once more with it). `emit_expr` boxes and unboxes at typed places (`convert_dynamic`, `dynamic::box_fn` / `unbox_fn`, an optional scalar and an empty literal included); a typed container held in a variable is not boxed (a hint to write `list[Any]`).
- **A program making HTTP requests is a component.** Its one host call is the `__waspy_http(method, scheme, authority, path, headers, body)` intrinsic, which the `requests` shim calls; its helper (`compiler::http`) drives `wasi:http` through the canonical ABI (return areas 8-aligned, a list the host answers placed by the exported `cabi_realloc`, a body written in 4096-byte chunks) and answers one str the shim parses (`R` + status + headers + body, or `E` + step + the `error-code` case). The preview 1 adapter takes its own memory from `cabi_realloc_adapter`, whose blocks are pinned in `http::PINS` so the collector never frees them. A module using the JavaScript bridge sends requests through `fetch` (`httpx`) instead and is refused here. `waspy run` and the HTTP tests run it with `wasmtime run -S http`.
- **`type_to_string()` is an exhaustive match.** Adding an `IRType` variant without updating `src/lib.rs` is a compile error — fix it there too.
- **Binaryen is a native dependency.** The `binaryen` crate needs a C/C++ toolchain to build. Optimization failures may stem from the build environment, not your code. It is behind the default `optimize` feature, so don't use it outside `src/optimize/wasm.rs`.
- **The website is built and deployed by CI, not served from the branch.** `.github/workflows/docs.yml` builds `playground/`, runs `just playground-verify`, builds the site with `npm run build` in `docs/`, and uploads `docs/_site/` to GitHub Pages on every push to `main`. `docs/_site/`, `docs/node_modules/`, and `docs/src/playground/compiler/` are build outputs and gitignored; never commit them, but do commit `docs/package-lock.json`. The `wasm-bindgen` crate pin in `playground/Cargo.toml` and the CLI version and checksum in the workflow move together.
- **Optimization is opt-in and must not affect correctness.** If a binary is only valid after `optimize_wasm()`, the codegen has a bug.
- **`SCRATCH_LOCALS` is a hard budget.** Codegen that overruns the reserved temporary locals will alias real variables and silently corrupt output. Raise the constant in `src/compiler/context.rs` if you need more. `HELD_LOCALS` / `HELD_F64_LOCALS` are the budget for held slots; exceeding them is reported, not miscompiled.
- **Every evaluation of a collection literal is a fresh `__alloc` block.** A literal builds straight into its own block, whose pointer lives in a held slot while the elements are emitted. Don't give anything a function can build a compile-time address: a function body runs once per call, so a static region would be one object shared by every call, and a recursive call would overwrite it mid-build.
- **Memory is reclaimed by a conservative mark-and-sweep collector** (`src/compiler/gc.rs`; critical rule 9). Blocks with an 8-byte header tile the heap; `__alloc` takes one from the free list of its size, else splits a large free block, else extends the heap, then zeroes it and pushes it on the root stack. A collection runs only at a safepoint (the end of a statement that called into the runtime, a loop's turn, a comprehension's turn), and only once enough has been allocated. Marking reads every word of every reachable block and treats one as a pointer when it lands inside an allocated block, so a reference must be stored whole, as an aligned i32; nothing is moved, so an address is stable while its object lives. Call `ctx.alloc_fn()` (not the `alloc_func_index` field) for the index of `__alloc`: it records that the module allocates, and one that never does carries stand-ins and no collector. A block of text (a str's or bytes', from `runtime::alloc_string` or `emit_alloc_string`) carries `gc::NOSCAN` in its second header word, so marking and the finalizer analysis never read its words; set it only on a block that can never hold a reference, never on a collection's header, which points at its data block.
- **Which locals are roots is decided by type, with one exception by name.** `compile_function` makes every named local that is one word and not typed `Int`, `Bool`, or `Float` eligible, plus a closure's cell (`__cell_*`, declared an int by the pass that makes it, and an address). A slot in the frame is given on the first store. Code that retypes a local as a reference calls `func.make_eligible`, and the function ends with a check that reports a local typed as a reference that is not eligible. A number stored into one of the program's own variables goes through `set_number_local`, which mirrors it only when the variable already has a slot.
- **Freed memory is reused, and a new block is all zeros.** Code may rely on the zeros (an instance's fields, an empty set's table). Nothing may key on an address beyond its object's life: the code point cache (`compiler::unicode::STR_CACHE_REGION`) is cleared on every sweep for that reason, and a new cache keyed by address has to be cleared there too.
- **A collection that lets go of an element clears its slot.** The collector reads a collection's whole block, unused capacity included, so `pop`, `remove`, `clear`, `del`, a dict's removal, a set's tombstone, and growth into a new block each zero what they vacate (`emit_zero_vacated`, `emit_forget_bucket_value`). A new operation that shrinks a collection or moves its elements has to as well, or what it removed stays alive as long as the collection does.
- **Static state that holds an object is a root by name.** The collector does not read the static region; `gc::static_roots` lists the words that hold objects (`host::STATE`: standard input's buffer, `sys.argv`, `sys.path`; `stdlib::OS_STATE`: `os.environ`; `http::PINS`: the blocks the preview 1 adapter keeps for its own state, handed out by `cabi_realloc_adapter`). A new static word holding a heap object goes in one of those ranges, or is added to the list.
- **A value returned to the host stays on the root stack.** A function called with the root stack empty leaves the reference it returns there, so the address the host was handed stays valid across later calls. It is never released: a way to do that belongs with the JavaScript bridge.
- **Finalizers run where CPython's reference counting would run them, in a module that has one.** `ctx.finalizer_reach` holds the classes that can reach an object with `__del__`; it is empty in most modules, and everything here is emitted only when it is not. A statement that may drop such a reference (`ctx.note_drop` at a store or for a call's result, `stores()` for the statements and methods that remove) is followed by a collection while a finalizable object is alive (`end_statement`), and so is a function's exit. The collector counts references among the unreachable blocks, finalizes at once what nothing else dead refers to (`GcFn::Peel`, in the order CPython's cascade would: what the caller just dropped first, an owner before what it held, a list or tuple last to first, a `FORWARD` block such as an instance, dict, or set first to last), and leaves what a cycle holds to a full collection. A call's arguments belong to the function called from the moment it starts (`begin_call_arguments`, `gc::ARGS_BASE_GLOBAL`), so they go when it returns. `del name` is the `DEL_NAME_FN` intrinsic, which `finalize::check_deleted_names` checks before any pass runs; a loop's hidden iterator and a `with` block's manager are deleted with it when the statement is done, and a generator that can be suspended inside a `try` gets a `__del__` that closes it.
- **`WASPY_GC_STRESS`** (read when a program is compiled, `gc::stress`) builds a module that collects at every safepoint and overwrites what it frees. A reference the collector could not see then reads garbage and fails a test, where an ordinary run would pass because nothing happened to reuse the memory. `just test-gc-stress` and a CI gate run the whole suite that way.
- **Module-level and class-level definitions that are not plain constants live in WASM globals.** `compile_ir_module` appends a synthesized `__module_init` (`MODULE_INIT_FN`) that assigns each one in CPython's order (`compiler::start`, from `IRModule::sources`: each file's top level in source order, a class's variables at its class statement as `Class.var`, an imported module at its first import), compiles it before every other function so each global's type is known, and runs it from the start section through a `() -> ()` wrapper that traps on a pending exception. A module using the JavaScript bridge has no start section, since its top level may call into JavaScript (`canvas = document.createElement(...)`), which instantiation cannot: its init begins by setting the `__waspy_started` global and runs from the export `__waspy_init` (`js::start_on_first_use`), which the loader calls before the first export it wraps and a host without the loader calls first (the harness's `start_bridge`). A module first imported in a function or the main block gets a late start of its own (`LATE_START_PREFIX`, run once behind a flag global, compiled right after `__module_init`), and the `IMPORT_MARKER_FN` call `ir::imports` left where the import was becomes a call of it. A pass that adds module definitions where a statement runs places them in that order with `IRModule::place_after`, as the decorator and metaclass passes do; the classes no file states (the standard-library passes' and the builtin exceptions) have their class variables evaluated first. A read is `global.get` (`ctx.module_global_index`, `ctx.module_global_types`); plain constants are still inlined. Globals start at `FIRST_MODULE_GLOBAL` (`gc::RUNTIME_GLOBALS`); the ones below it are the runtime's: the end of the heap, StopIteration, the pending exception's class id (`EXC_TYPE_GLOBAL`), the call depth (`CALL_DEPTH_GLOBAL`), the pending exception object (`EXC_VALUE_GLOBAL`, `src/compiler/exceptions.rs`), and the allocator's and collector's state (`src/compiler/gc.rs`, where `initial_global` says what each starts as). A runtime global is added at the end of that list in `gc.rs`, which moves `FIRST_MODULE_GLOBAL` up. A class variable assigned through its class anywhere (`Counter.count += 1`) is always a global, so every reader, through the class or through an instance, sees the write; one that is also assigned as `self.<name>` gets an instance field too, which shadows it for that instance as in CPython. Don't inline a non-constant module definition at a read site: that made every read a new object. A name declared `global` in any function (`IRStatement::Global`, collected by `function::global_declarations`) is always a WASM global, even when its definition is a constant, and is kept out of the constant-folding map so definitions computed from it keep their import-time value. In a function, `ctx.declared_globals` holds the declared names and `assigns_module_global` routes an assignment to `global.set`; a rebinding keeps the type the module init recorded, and a global bound by a loop, unpacking or `with` is refused.
- **Compare values through `src/compiler/equality.rs`, never by word.** `emit_values_eq` / `emit_values_order` / `emit_value_hash` (with the `*_unsupported` checks first) are the one implementation of `==`, ordering, and hashing; `emit_slot_eq_needle` and `emit_set_hash` route through them, so `in`, `index`, `count`, sets, and dict keys agree. Comparing two collection pointers or two string offsets with `i32.eq` is identity, which is a wrong answer for `==`. A user `__eq__` that can raise is refused inside these sequences, because the unwind check after a call assumes no extra blocks are open.
- **Multi-file compilation shares one flat namespace.** Two files defining the same function, class, or module variable name is a hard error naming the file, never a silent pick of one (the same constant in both is one constant, unless a function declares it `global`). Each file is lowered on its own, module passes included, so two files that use one standard-library module each carry what its pass wrote. `ir::merge::reconcile` makes the incoming file's module one that can be appended: a compiler-written function or class the program already has, written the same (the numbers of lambdas lifted out of it aside), is left out, a class both have is the union of the two when what they share is the same, and `re::renumber_cache` numbers each file's `re._Cache` patterns apart (one pattern written in two files is one object). Anything else defined twice and differently is an error naming it, so a new way for a pass's output to vary by file fails loudly, not wrongly. For the copies to be the same, a pass must write a module's shared code for what the whole program uses, not the file: the files are lowered twice, and `ir::program` carries what the first lowering recorded (`flag`, `entries`) to the second. `logging` shares its format table and `extra=` fields, and `asyncio` whether tasks are made, whether the bridge is used, and every file's coroutine functions with their results (so an imported coroutine is typed where it is awaited). A pass that shapes shared code by something it reads from the file records it there, and one that numbers what it writes numbers it per function, as the coroutine pass numbers its temporaries. Memory layouts are merged via `merge_from()`, so don't assume single-file offset assumptions hold. Anything else that merges per file (`IRModule::dispatch_tables`, imports, sources) has to be extended in the merge loop in `src/lib.rs` too, which puts every class after its bases (`bases::in_base_order`), since code generation lays a class out over them.
- **A file knows another file's definitions only by what that file recorded.** `ir::shared::record` keeps a file's definitions under a key and `Imported::of` reads them back under the names this file's imports give them (`from mod import f as g`, `mod.f`): constructor and function signatures (`finalize::resolve_keyword_arguments`, which places a call's keywords and defaults), `collections` user classes, and whole classes (`ir::bases`). `lib.rs` records every file's classes first (`record_classes`), then lowers the files with bases before subclasses (`bases::lowering_order`), then again for good. A pass that meets an imported class or function reads it this way and never guesses; one that records a file's classes goes through `shared::record`, which leaves the borrowed ones out (`bases::is_borrowed`). `give_back` drops a borrowed class with what the passes wrote for it alone, found by the names each definition mentions, so a pass that lifts code out of a class names it with the class (`__genmethod_<Class>_<method>`). Enum classes and pydantic models are written out from their class statement, so deriving from one in another file is refused.
- **Decorators are an allowlist, and so are called names.** `src/ir/converter.rs` classifies every decorator on a function (`classify_function_decorator`) and class, and `ir::decorators::method_kind` classifies every one on a method; anything not on the list is a compile error. Supported: the method kinds (`@staticmethod`/`@classmethod`/`@property`/`@<name>.setter`), `@abstractmethod`, `@dataclass`, `@functools.total_ordering`, `@functools.singledispatch` with `@f.register`, the caching decorators (`@lru_cache`/`@cache`/`@wraps`, accepted because they change nothing a compiled module can observe), and a decorator that is a function of this module (`FunctionDecorator::User`). Likewise, a call to a name that is neither a compiled function nor a builtin codegen implements is refused, not compiled to 0. Adding a decorator or builtin means adding it to the allowlist *and* implementing it, never just the former.
- **A place that holds instances is typed as their nearest common base.** A method call dispatches from the receiver's static class (virtually only when something below that class overrides the method), so a list, dict value, local, or field holding a `Circle` and a `Rect` must be typed `Shape`, or `Rect` runs `Circle`'s method (#128). Literals unify in `literal_element_type` (`src/compiler/expression.rs`), reassigned locals and collection writes in the local pre-pass (`widen_class_local` / `widen_class_element` in `src/compiler/function.rs`), and fields in the class layout pass in `src/compiler/module.rs`. Whatever a widening misses is caught by `check_class_store` at the store and refused. Types are per function, not per program point, so a widened local only exposes the base's fields and methods.
- **Iterators are consumed through the IR, not by codegen.** `src/ir/generators.rs` rewrites a `for` over a generator or `__next__` class into a `__next__` loop, and a comprehension's first iterable into a call to a synthesized `__drain_<Class>` helper (`DRAIN_FN_PREFIX`, kept out of exports and function metadata) that returns a list. Codegen only ever iterates collections and ranges and refuses anything else, so a new construct that iterates must go through this pass or refuse an iterator. A `zip()` lowers to per-round pulls into value temporaries (`ZIP_VALUE_PREFIX`), binding the targets only once every iterable has produced, so an early stop leaves the targets as CPython does. An iterator in a comprehension's inner `for` clause is refused, since inner iterables are evaluated twice (to size the result, then to fill it). A `next(it)`, and a `__next__` / `send` call the pass resolves to an iterator class, is wrapped in the `NEXT_FN` intrinsic (`__waspy_next`), whose codegen checks the StopIteration flag after the pull: inside a `try` it raises `StopIteration` to be caught, in a `__next__` it ends the caller's iteration, and in a generator's body it is `RuntimeError: generator raised StopIteration`. A method that returns an iterator is resolved by its receiver's class (a local, a module variable, or a class variable), since two classes can share the name.
- **A loop walks its collection as CPython's iterator does.** A list is walked to wherever its end is at each step; a dict or set is held to the size it started at (raising `dictionary changed size during iteration` / `Set changed size during iteration`), and a dict also to the key it bound last staying at its position (a key renamed at the same size raises `dictionary keys changed during iteration` at once, since CPython's answer there depends on its table's layout); an `OrderedDict` and a `deque` raise their own `mutated during iteration`. The `for` statement and comprehensions do it in codegen (`function::Walk`, `emit_walk_check`, `emit_set_seek_live`: a set is walked bucket by bucket through its live table, which mirrors CPython's), and dict views and a generator's suspending loops in IR through the `__walk_next` / `__walk_at` intrinsics (`ir::WALK_NEXT_FN`, `WALK_AT_FN`, typed in `infer_value_type`, `infer_field_value_type`, and the generator pass's `kind_of`), whose list, tuple, str, and range forms `dunders::rewrite_walk` turns back into indexing. The check raises only where the raise analysis says the function can: a loop whose body changes a dict or set (`ir::may_change_collection`) or a walk flagged as one counts, and `ctx.current_raises` makes the check trap in a function no caller looks for an exception from (a collection changed through a call). A comprehension's result grows past the size counted for it (`emit_comp_room`), since its source can grow while it is walked. A new construct that walks a collection goes through these, never a length read once.
- **A generator expression is a list where it is made, unless it is read in place.** The converter writes a `for` over one with a single `for` clause as the expression's own loop (`lower_for_loop`, its variables renamed apart as a comprehension's are), and `any()` / `all()` of one as `ANY_GEN_FN` / `ALL_GEN_FN` around a comprehension, which `emit_decided_comprehension` compiles to stop at the deciding element (pulling an iterator source one value at a time). Anywhere else it is lowered as a list comprehension, which the Limitations page lists, and `next()` of one is refused. It is accepted only where something walks it once, which `core::parser::validate_generator_expressions` decides on the syntax tree before lowering: an argument of a builtin that takes an iterable (`GENERATOR_CONSUMERS`), of a name or module the program imports from the standard library, or of a collection's method (`GENERATOR_CONSUMING_METHODS`), a `for` statement's iterable, or a comprehension's. Kept in a variable, returned, stored, passed to a name the program defines, or given to a builtin that would show it for a list (`GENERATOR_OBSERVERS`: `print`, `len`, `bool`, ...), it is refused, because a list can be walked twice, measured, and printed where CPython's generator cannot. A new builtin or collection method that walks an iterable once joins those lists
- **A check that needs every type waits for code generation.** The local scan runs `dunders::rewrite` and type inference over statements before a comprehension inside them has typed its variables. `ctx.scanning` is set while it runs, and a check that would refuse an incomplete type there (a constructor variant's argument, `rewrite_variant`) defers to code generation instead.
- **A loop over `.items()`, `.keys()`, or `.values()` is decided by `ir::dict_views`.** The converter lowers it as any loop over a method call. The pass then walks the dict's entry slots in place (`__walk_next` steps it, checking the dict did not change, and the `__dict_key_at` / `__dict_val_at` intrinsics read the entry, over a `DICT_VIEW_PREFIX` local, allocating nothing), unless the receiver is an instance of a class that defines the method, which keeps the call (and a generator method's loop goes on to `ir::generators`). It types receivers with `ir::infer` plus what each class's methods store in `self.<field>`; a `Counter`, `defaultdict`, `OrderedDict`, or `ChainMap` walks the dict it reads as (`<data>` / `<view>`). A module variable is typed by its definition and every function assigning it (`global_types`), less the names a function binds itself. A receiver it cannot type is walked as a dict, and codegen refuses `len()` of any instance there with a hint, one with a `__len__` included: a `Counter`'s fields were once read as a dict's entries. A shape the walk does not cover (`for kv in d.items()`) stays a loop over the method's result, which codegen builds as a list.
- **`@singledispatch` dispatch is static.** `IRModule::dispatch_tables` (`IRDispatch` in `src/ir/types.rs`) carries each base function's registered arms; the converter fills it, `compile_ir_module` copies it onto `CompilationContext`, and the `FunctionCall` arm in `src/compiler/expression.rs` picks the arm from the *static* IR type of the first argument. There is no runtime type tag on scalars, so an argument whose type is `Unknown` is refused rather than guessed.
- **stdlib support is an allowlist.** Only modules in `is_stdlib_module()` are recognized; everything else is treated as a user-written module: multi-file compilation links it into the single output module (namespace calls, aliases, and constants resolve statically), and `compile_python_file` resolves it from disk next to the entry file. `importlib` is on it as a compile-time-only module: `importlib.import_module` and `__import__` with a constant name are the import they name, and a computed name is refused.
- **Imports are resolved on the AST, before lowering.** `ir::imports::resolve_module_bindings` reads every scope. A standard-library alias (`import math as m`) becomes the module's own name at each read, and the import `import math`. An import in a function or the main block moves to module level under its name, refused where CPython would not have bound it (a read before it or in another function, an import inside an `if`, a loop, or a handler, a name also assigned), and leaves an `IMPORT_MARKER_FN` call in its place for a user module, which `compiler::start` turns into that module's late start. A constant `importlib.import_module` / `__import__` is the import it names (`__import__("a.b")` answers `a`). A standard-library module's name read where nothing imports it is refused, as CPython raises `NameError`. So downstream code only ever sees a module by its own name, and a pass or code generator that recognizes `math.floor` needs no alias handling. `compile_python_file` finds the user modules to link from each file's syntax tree (`ir::module_dependencies`).
- **A stdlib function is implemented, or refused by name.** A module constant is read (string constants are folded to interned literals in the converter), and `from math import pi` reads through `ctx.stdlib_imports`. A call the codegen modules or the IR passes do not implement reaches one path in `src/compiler/expression.rs` (`stdlib_call_name`), which refuses it naming the dotted function; a refusal never names a planned release version. Implementing a stdlib function means replacing that refusal for it, never adding a placeholder value. Constant `re.sub`/`re.escape` calls are still folded in the converter (`fold_re_call`) where the `regex` crate and CPython provably agree, and left to the run-time engine otherwise.
- **Standard-library modules written in IR follow one shape.** A pass runs only when the module imports its module, and finds the program's names for it (`import logging as lg`, `from re import compile`) through a `Bindings` of the imports. Its classes are named `module.Class` (`datetime.date`, `logging.Logger`, `re.Match`, `json.JSONEncoder`, so `type(x)` prints `<class 're.Match'>`, `build_class_name` in `exceptions.rs`), and annotations name them through the module (`type_annotation_to_ir_type` maps `datetime.X`, `json.X`, `logging.X`, `re.X`). Its functions take a prefix (`__datetime_`, `__logging_`, `__re_`, ...) listed in `is_internal_function`, so they stay out of exports and metadata. It interns every string its code uses (`memory_layout.add_string`). Module state lives in class variables of a class the pass puts first in `module.classes` (`logging._State`, `re._Cache`), since class variables are initialized before the program's own definitions. A class whose instances CPython makes immutable carries `FROZEN_VAR`, so assigning a field is refused.
- **A method can have variants by its argument's type**, named `method<encoded type>` (`collections::spec::variant`): `setLevel<int>` and `setLevel<str>`, `__sub__<datetime.timedelta>`. Code generation picks the variant for the argument's static type (`dunders::rewrite_variant`, `rewrite_binary` for operators), an int taking a float variant when there is no int one. It is how a builtin method that accepts several types is written in IR.
- **`UserDict`, `UserList`, and `UserString` are ordinary classes, not views of a builtin.** `src/ir/collections/user.rs` writes CPython's methods in IR through `self[k]`, so a subclass's override is reached by the usual virtual call; `<view>` gives what walks them `data`. `ctor::prepare_user_classes` resolves a subclass's base (`IRClass::bases` holds the specialized `UserDict[str, int]`; a bare base's types are inferred), types its overrides from the base, and writes `self.__class__(...)` methods again per subclass (`user::wrappers`), since no class can be called through a value. Their hidden names: `<wrap>` (a slice's result), `<walk>` (a `UserString` yields instances), `<mapping>` (`dict(self)`, through `__getitem__`), and the class variable `<refused>`, which `dunders::is_refused` reads at each use. A `for` over `.items()` or `.values()` reads each value as it goes (`dict_views::walk_mapping`).
- **`bytearray` is a class written in IR, named as the builtin.** `ir::bytearray` makes the class `bytearray` only when the program uses one (a call, an annotation, `isinstance`), and keeps a program's own `bytearray`. An instance holds a `list[int]` (`data`); every value stored is checked to be a byte and every index to be in range, with CPython's errors. Walking it reads the list as it is at each step (`<walk>`), as CPython's iterator does; read whole it is the bytes of its values (`<view>`), which is how it compares against bytes or another bytearray and what `bytes(b)` copies (`dunders::rewrite_view`); a slice is a new bytearray (`<wrap>`); and `bytearray(x)` is `bytearray().<from>(x)`, whose variant code generation picks by `x`'s type. Codegen knows it by name in a few places: `hash_unsupported` refuses it as a set member or dict key, `build_class_name` prints `<class 'bytearray'>`, and the bridge's `assign_to(b)` (the method `<assign_js>`, made only in a module using the bridge, with the `byte_format` import for Pyodide's format check), `assign(b)`, and `to_js(b)` take one (`compiler::js`)
- **Hidden names carry facts between passes and codegen.** The `collections` markers (`<view>`, `<data>`, `<from>`, `<delegates>`, `<frozen>`), and keywords no Python call can spell: the converter adds `__log_line` to calls of logging methods (from the parser's line table, `core::parser::line_of`), the logging pass adds `__log_func` and pre-lowers a literal message's `%` formatting into `__log_text` over `__log_arg<k>` placeholders, and codegen consumes them on a `logging.Logger` receiver (`dunders::log_parts`) and strips them from any other. A logging call that is a statement evaluates its arguments, then formats the message only if the logger is enabled for the level.
- **Method calls take keywords and defaults at codegen.** The receiver's class decides which method is called, so `dunders::place_method_keywords` places keywords by name and `fill_method_defaults` fills constant defaults; `super().m(...)` is placed against the method it reaches (`place_super_arguments`). Where an override reachable from the static class has another default, the argument is the `METHOD_DEFAULT_FN` marker, which the call replaces with the default of the instance's class (`emit_method_default`), and a keyword an override takes in another place is refused. A class named at the call (`A.make()`) is exactly that class.
- **Static and class methods dispatch on the class.** `cls` is a `ClassRef` holding the id of the class called on (`ctx.in_classmethod`), so `cls.x` selects by id, `cls(...)` makes an instance of whichever class it is (`emit_construct_by_id`, one arm per subclass, each placed against its own `__init__`), and `cls.m()` or `self.m()` goes through the vtable when `m` is overridden (`emit_class_dispatch`). Overrides of these may differ in signature, since most calls name the class; a call that could reach several such versions is refused where it stands.
- **An optional string or instance is used as CPython uses the value.** `Optional[str]` is a single word, the string's offset or 0. Converting it to `str` checks for None (it traps); `x == s` compares the text (`__optional_text_eq`); `+`, `len()`, `int()`, and `float()` raise CPython's `TypeError` on None; a method call or attribute read on an `Optional[str]` or `Optional[Class]` goes through `__some`, which raises `AttributeError` (or the error a third argument names, as `x[k]`'s `TypeError`). Because these checks raise, a function that reads an optional reference and uses it counts as one that can raise (`may_deref_none` in `module.rs`).
- **`logging`'s configuration is compile time, its records run time.** `dictConfig()` is expanded where it is called (`ir/logging/config.rs`), like `basicConfig()`, because its dict has no one type; a module constant it read is removed once nothing else reads it. `extra=` keys and a filter's `record.x = ...` are collected before anything is rewritten (`collect_extras`) into a typed field of `LogRecord` each, behind a property that raises when this record lacks it, and `logging._Extra` carries a call's values through the hidden `__log_extra` keyword. `exception()` reads the innermost handler's value through `CAUGHT_EXC_FN`, so it is refused outside an `except` block in that function; `exc_line` writes the last line that stands in for the traceback. `lower_logging` wraps the `__main__` block in `try`/`finally` around `shutdown()`, which is `atexit`'s call. Classes of `logging.handlers` are made only when the program imports it or `logging.config`. `fileConfig()` is expanded the same way from its file, which is read when the program is compiled: `CompilerOptions::data_files`, filled from disk by `compile_python_file*` and `compile_python_project*` for a path inside the program's directory, and kept for the pass in `core::data_files`. The expansion starts with a call of `FILE_CONFIG_CHECK_FN`, which raises CPython's `FileNotFoundError` for a missing file and `RuntimeError` for one that is not the text compiled. A module has that function only when it calls `fileConfig()`, which is how code generation knows to refuse a read of a logger's `propagate` or `disabled` (`check_logger_flag`): CPython stores the file's ints there, and they are bools here. With nothing being compiled (function metadata) the call is left as its marker.
- **`re` patterns are compiled with the program.** `src/ir/re/parse.rs` is a port of CPython 3.13's parser (its `re.error` messages and positions are reported at compile time), `compile.rs` turns the parse into a program, and `vm.rs` is the backtracking matcher, written in IR, whose repeats follow `sre`'s `MAX_UNTIL`/`MIN_UNTIL`. Each distinct pattern and flags is one `re._Cache` class variable; a pattern is an instance of `_Pattern0`, `_Pattern1`, or `_PatternN` by its group count, because `findall` and `split` answer different types. The classes are built once per text kind (`classes::Text`): a bytes pattern's are named `_B*` (`re._BPattern0`, `re._BMatch`) and print as `re.Pattern` / `re.Match`, they are made only when the program uses a bytes pattern, and the parser takes CPython's bytes branches for them (`parse_pattern(.., istext)`), with ASCII classes and case unless the UNICODE flag is set. A pattern written as a literal, a module constant, or a compiled pattern held in a module variable is compiled this way. Any other pattern is compiled when the program runs: the pass makes it a call of `__re_compile(pattern, flags)` (`__re_b_compile` for bytes, which the pass sees only as a constant or a parameter declared `bytes`), which keeps a cache in `re._Cache` and builds a `re._PatternR` from what `runtime.py` answers. `runtime.py` is `parse.rs` and `compile.rs` written again in the Python subset, function for function, grafted just before code generation (`ir::re::with_runtime`, as the `str` helpers are), so a change to one is made to the other: they must give the same program for the same pattern. It also runs under CPython (with `PatternError = re.error`), which is how the two are compared. A run-time pattern's group count is not known to the compiler, so `_PatternR`'s `findall` and `split` answer strs and raise `NotImplementedError` where CPython's answer is another type, and what the written path refuses (`\N{name}` aside, which needs the names table) raises it too. `tests/fixtures/re/runtime_patterns.py` runs several hundred patterns through it; its expected output is CPython's, regenerated by the command in the file's header.
- **The `__main__` block is the entry point.** In the module that is `__main__`, the converter lowers the block's body to the function `MAIN_BLOCK_FN` (`src/ir/entry_points.rs`, internal), declaring `global` the module variables it assigns, and `_start` (`host::build_start`) runs it, or `main()` for a `__main__.py` or CLI script without a block. A module with neither is a library with no `_start`. Every definition is made before `_start` runs, so a block that reaches a name defined after it is refused (`check_main_block_order`). An imported module's block is skipped.
- **`__name__` is the module's.** The converter lowers it to `"__main__"` in the entry file and to the module's dotted name in an imported one (`lower_ast_to_ir_named`, which the multi-file path in `lib.rs` uses).
- **An untyped place holds one word, read as an int.** An unannotated parameter or return (`IRType::Unknown`) and the elements of a bare `list`/`set`/`dict` parameter or return (`IRType::Any`) take only ints, bools, None, and functions; `check_untyped_store` refuses anything else at the argument, return, field, or collection write, because a string loses its length and a float its width on the way. A bare annotation on a variable or field is different: its elements infer from the value (`elements_from_value` in the converter). `len()` of an untyped value is refused for the same reason. An empty literal with no annotation (`seen = []`, `d = {}`) is a local whose element types the local scan takes from the first value stored in it (`adopt_element`; `scanned_type` and `ctx.loop_elements` supply a loop variable's element type, which the scan otherwise leaves to codegen), and `emit_collection_element` refuses a value that is not one word stored into a collection whose element type is still unknown, where it would be read back as its address.
- **A lambda is typed from where it is used.** `compiler::closures::type_closures` types a lifted closure's unannotated parameters from the calls the module makes of it (direct calls, a `sorted()` / `min()` / `max()` key, `reduce`) when they agree, and where it is passed to a parameter declared `Callable[[...], R]` (a function of the module, or a method found from the receiver's class), its parameters take the declared types and an unannotated result takes `R`. That result is then checked against the body's returns like any annotation, so a body answering another type is refused. A parameter nothing types stays an untyped word.
- **Keyword arguments are `IRExpr::Keyword`.** The converter keeps them after the positional arguments; `finalize::resolve_keyword_arguments` places them by name for this module's functions and constructors, before the generator and `with` passes (whose expression walkers have wildcard arms). One that reaches codegen is refused, never dropped.
- **Every call to a module function is checked against its signature.** `finalize::place_keywords` runs for every call to this module's functions and constructors, with or without keywords, so a surplus positional argument or a missing one is a TypeError at compile time. Keyword-only parameters are `IRParam::keyword_only`, appended after the positional ones; they are accepted on functions and `__init__`, and refused on other methods and on lambdas. A class with no `__init__` along its chain is not checked.
- **An exception raised inside an expression must know how many blocks the expression opened.** `emit_exception_transfer` (`src/compiler/function.rs`) branches to the enclosing `try` handler by block depth, and an expression that wraps nested emission in its own WASM blocks (the right operand of `and`/`or`, a comprehension's loops and filters, a conditional expression's arms) adds to that depth. Each one records it with `ctx.enter_expr_blocks(n)` / `ctx.exit_expr_blocks(n)` (`ctx.expr_block_depth`), and a new one must too. Forgetting it branches one frame short: a raising comprehension inside a `try` loops forever, and a raising `and` operand produces an invalid module.
- **Conditional expressions are typed by unifying their arms.** `conditional_type` (`src/compiler/expression.rs`) dry-runs each arm with `probe_type` into a scratch function, then takes the common class base, makes `Optional` from a class and None, takes the element type of the non-empty arm for an empty collection, and converts an int arm to float only when float is expected, which `check_widening` then refuses where the value is stored. Arms with no shared type are refused rather than coerced, so `1 if c else 2.5` is an error where nothing expects a float.
- **`and` / `or` are a truth test or an operand.** Where the whole expression is tested for truth (an `if`, a loop's test, a filter, a conditional's condition, `not`, and so `bool()`), `emit_condition` sets `ctx.truth_test` and `emit_bool_op` tests each operand for truth (`emit_truthiness`), so the operands need no type in common, and a JavaScript value is tested as Pyodide tests it. Used as a value, `emit_bool_value` answers an operand, as CPython does: the left is evaluated once and held while it is tested, and the two are read as one type, unified as a conditional's arms are (`conditional_type`), with an `Optional` left of `or` read as what it holds and `c and x or y` emitted where only the true value of `c and x` is wanted (`emit_or_of_and`). Operands with no type in common are refused there. `bool_op_type` gives the same type to the local scan and field inference. A new construct that tests a value for truth goes through `emit_condition` and `emit_truthiness`, never a value emitted as a bool
- **A None-valued call pushes nothing; a None value pushes 0.** Builtins and user functions declared `-> None` leave nothing on the stack (`finish_user_call` drops the callee's word), so an expression statement drops nothing after them. Where such a call's value is used, emit it with `emit_value`, which pushes the word 0. `x is None` compares words, so it is refused where None and 0 share one (untyped values).
- **An optional number is boxed.** `Optional[int]`, `Optional[bool]`, and `Optional[float]` are a pointer to a heap cell holding the number, with None the null pointer, so None is told apart from 0. `emit_expr` (a wrapper around `emit_expr_inner` in `src/compiler/expression.rs`) does the conversions at the boundary from the expected type: it boxes a number going into an optional slot (`emit_box`) and unboxes an optional going into a plain number slot (`emit_unbox`), which traps on None, since CPython would pass the None on and no catchable error here is its answer. Arithmetic or a comparison on an optional number raises CPython's `TypeError` when it is None (`unbox_operands`). `boxed_scalar` says whether a type is one; anything that reads an optional's word as a number (a store, `str()`, a dict value) has to go through these or it reads an address.
- **A number is stored as the kind its place declares, so another kind is refused.** A float place cannot remember that it was given an int, so `f(5)` for `x: float` would print `5.0` where CPython prints `5`, and a bool in an int place `1` for `True`. `check_widening` (`src/compiler/expression.rs`, called from `emit_expr`) refuses an int or bool emitted where a float (or `Optional[float]`) is expected, and a bool where an int is; an int literal is emitted as the float, so it is recognized by the expression. It does not refuse where only the number is used, since the answer is CPython's either way: an expression emitted right after `ctx.numeric_operand.set(true)` (a comparison's right operand, a `math` argument, an argument to a standard-library class or function) is skipped, and only that one expression, since `emit_expr` takes the flag; code a standard-library pass wrote (`is_stdlib_code`: a `module.Class`, or a pass's function prefix) is skipped too. A new place where an int converts into a float with CPython's answer sets the flag before emitting the operand. Other scalar mismatches (an int where a str is, a str where an int is) are refused by `check_scalar_store` at arguments, assignments, fields, and setters, and a module constant whose value is not its annotation's kind where it is inlined.
- **A program imports only the WASI functions it uses.** `src/compiler/host.rs` imports from `wasi_snapshot_preview1`, each function on first use (`print` imports `fd_write`, `input` `fd_read`, `sys.argv` the args functions, a raising `__main__` `proc_exit`, `open()` `path_open`, the prestat functions, and `fd_close`, `os.remove()` `path_unlink_file`, `os.rename()` `path_rename`, `os.listdir()` `path_open` with `O_DIRECTORY`, `fd_readdir`, and `fd_close`, `os.path.getmtime()` `path_filestat_get`), so a program that does none of these imports nothing and must stay that way. `open()` resolves a path against the host's preopens as wasi-libc does and raises CPython's `OSError` subclass, with its POSIX errno and message, for the WASI errno it gets. File I/O has no other interface. A program with a `__main__` block is a WASI command exporting `_start`. HTTP is the one preview 2 interface: a module holding the `requests` shim (`http::uses_http`, which looks for its `_send`) imports every `wasi:http` function it calls (`HttpImport::ALL`), exports `cabi_realloc` for the lists the host answers, and is made a component.
- **A coroutine is a generator's state class with another protocol.** `async def f() -> T` is typed `IRType::Coroutine(T)` by the converter, and `ir::coroutines` makes it a class `__Coro_f` deriving from `asyncio._Coro[T]` (a coroutine method is lifted to a function first, `CORO_METHOD_PREFIX`), so `IRType::Coroutine` never reaches codegen. `await x` is a call of the `AWAIT_FN` intrinsic (`__waspy_await`) until the pass expands it into a loop over `x._aw_next()` that yields what `x` waits on, then reads `x._aw_result()`; a task's cancellation is thrown in through `_aw_throw` (the `__coro_thrown` / `__coro_throw` fields) down to the innermost await. An `await` inside an expression is hoisted into its own statement, what CPython evaluates before it computed into a temporary first; one CPython may not evaluate, or evaluates repeatedly, is refused. A coroutine called and never awaited (`check_dropped`) is refused. A coroutine returning a value declares its type, because the runtime is specialized per result type (`asyncio.Task[int]`, `asyncio.Future[T]`). `with` in a coroutine is desugared as in a generator (`context_managers` treats both alike), a `try`/`finally` the state class handles rather than a copy of the exit inlined before each `return`, which would run it twice.
- **`asyncio` time is integer nanoseconds held in a float.** The loop reads WASI's monotonic clock (`CLOCK_FN`, `clock_time_get` id 1) and waits for its next timer through `poll_oneoff` (`WAIT_FN`; `IDLE_FN` waits forever, as CPython's loop with nothing to do does). Timers are ordered by deadline and then by the order they were set, so equal delays fire in CPython's order. In a module using the bridge the loader drives the loop instead (`__waspy_drive` answers the milliseconds to the next timer, or -1), and a promise awaited inside `asyncio.run()` raises `RuntimeError`, since the loop cannot hand control back to JavaScript there.
- **A JavaScript value is a handle into a table on the JavaScript side.** `IRType::JsProxy` is a block holding an i32 handle, flagged `gc::JSREF | NOSCAN`; the sweep calls the `release` import for each one it frees, and each new handle charges `gc::JS_VALUE_CHARGE` toward the next collection, so a loop making JS values collects. Operations on a proxy are rewritten first in `dunders::rewrite` (`compiler::js::rewrite`) into `__js_*` intrinsics, and a proxy is converted where it is stored into a typed place (`convert_at_store`, after `root_value` in `emit_expr`), with Pyodide's rules and a `TypeError` for another kind. Containers cross through JSON (`to_py()`, `to_js()`). Any attribute, call, or item can raise, so in a module using the bridge every function counts as one that can raise. Such a module imports every `waspy_js` function (`JsImport::ALL`), unlike WASI's import on first use, because the loader provides them all. `CompilerOptions::js_exports` (the `JS_EXPORTS_KEY` metadata) gives a module that does not import `js` the export wrappers too.
- **A `finally` runs whole while an exception is in flight.** The pending exception is parked in the function's `__fin_code_N` / `__fin_value_N` locals while the `finally` body runs and restored after it (`finally_locals` in `compiler/function.rs`), so a call inside the body does not see the exception as its own and stop the block early. A new construct that runs code during an unwind parks the exception the same way.
- **Classes are values: `IRType::ClassRef`.** A class name used as a value, `type(x)`, `x.__class__`, and a `type[A]` annotation are a `ClassRef(A)`: the class or a subclass, held as its class id, compared by identity. Its class variables are read by selecting on the id (`emit_class_var_by_tag`), and `str()` gives `<class 'mod.A'>` from the class's module (`CLASS_MODULE_KEY` metadata for a class merged from another file). Calling one held in a variable is refused. `check_class_store` refuses a `ClassRef` stored where an instance is expected, and the reverse.
- **An instance reads a class variable until it has its own value.** A name both defined in a class body and assigned as `self.<name>` somewhere in the hierarchy gets a field and a hidden `<assigned>` flag beside it (`shadowed_class_vars` in `compiler/module.rs`, `ctx.assigned_flag`): a read takes the field once the flag is set and the class's value until then (`emit_shadowing_field`), and every store sets it. A class whose `__init__` always assigns the field first has no flag. Code that stores a field directly has to set the flag.
- **Classes take several bases, along CPython's MRO.** `ClassInfo::mro` is the C3 linearization (`c3_linearization` in `src/compiler/context.rs`; an inconsistent order is CPython's `TypeError`), and inheritance of methods, fields, and class variables (`class_var_owner`) follows it. `is_class_or_subclass` and `common_base` are MRO-based, and `super()` resolves to the next class in the instance's MRO (`super_targets` / `emit_cooperative_super_call`), so a diamond's `__init__` chain runs each class once. Classes of one multiple-inheritance group share field slots, so a field has one offset whichever base reads it. A base is a class the module holds or a marker that adds nothing an instance has (`MARKER_BASES` in `compiler/module.rs`: `object`, `abc.ABC`, `Generic`, `Protocol`); any other name is refused where the class is laid out, a builtin value type (`BUILTIN_TYPE_NAMES`) with a hint to subclass `collections.UserList` and its kin, and the converter refuses a base that is not a name, a dotted path, or a subscripted `collections` user class. A base left out of the class was a silent wrong answer (`isinstance(Stack(), list)` False)
- **User decorators and metaclasses are specialized at compile time.** There are no function or class objects created at run time, so `ir::decorate` instantiates a decorator's body once per decorated function (the original kept under `DECORATED_FN_PREFIX`, the decorator's variables becoming per-application globals, its other statements run by the module init at the `def`'s position), and `ir::metaclasses` specializes a metaclass's `__new__` / `__init__` / `__call__` per class it makes (`METACLASS_FN_PREFIX`), with the attributes they give the class becoming its class variables (`IRClass::deferred_vars`, defined at `IRClass::position`). A shape either pass cannot specialize statically (a decorator on a method or that is a class, the `namespace` argument, `__prepare__`, calling a metaclass directly) is refused, not approximated.
- **Synthesized functions stay out of the public surface.** `ir::is_internal_function` (`src/ir/decorate.rs`) names the prefixes of functions the passes create (`DRAIN_FN_PREFIX`, `DECORATED_FN_PREFIX`, `GEN_METHOD_PREFIX`, `METACLASS_FN_PREFIX`, the standard-library passes' prefixes, and `STR_FN_PREFIX`); exports and function metadata skip them. A pass that synthesizes a function gives it a prefix and adds it there. The module starts (`__module_init` and the late starts) are kept out of exports by `MODULE_INIT_FN`, the prefix of every one.
- **A `str` is a sequence of code points.** Strings are stored as UTF-8 with a byte length, but `len`, indexing, slicing, `find`, padding, and iteration count characters, as CPython does. A string method is ported from CPython's `unicodeobject.c` twice over one set of tables: `core::unicode` for folding on a literal, and `compiler::unicode` (the tables laid out in memory) for run time, so both give CPython's answer. `src/core/unicode_tables.rs` is generated by `scripts/gen_unicode_tables.py`; regenerate it, never edit it. A method expressible over the ones codegen implements (`removeprefix`, `partition`, `rfind`, `rsplit`, `splitlines`, `zfill`, `expandtabs`, `replace` with a count) is written in IR instead, in `ir/str_methods.rs`: a `__str_*` helper added to the module just before codegen (`with_str_helpers`, so merged files never define one twice) only when the program calls a method of that name, reached through `dunders::rewrite_str_method`, which places positional and keyword arguments and fills defaults. The raise analysis (`scan_expr_calls`) links a method whose helper raises to the helper, so its callers check. `casefold`, `isprintable`, and `isidentifier` read three more classes and one more map of the same generated tables (`Class::Printable`, `XidStart`, `XidContinue`, `CaseMap::Fold`); a new table goes at the end of `Class::ALL` or `CaseMap::ALL`, which lays the tables out in memory.
- **Runtime helpers are built on demand.** Code that needs a shared routine (float formatting and parsing, string case mapping, file I/O, class names) asks `ctx.helper(Helper::...)` for its function index; once every function is compiled, the module assembler builds each requested helper (`src/compiler/runtime.rs`, which may request others) and appends it. A program that never calls one carries none of it. Prefer a helper over inlining a long sequence at every site. Two helpers wait until it is known whether the module allocates (`GcFn::Safepoint` and `GcFn::Root`, built as no-ops in one that does not), as each function's prologue and exit do (`CompiledFunction::finish`).
- **MSRV vs CI mismatch.** `Cargo.toml` declares MSRV 1.70 but CI builds and lints with Rust 1.97. Don't rely on >1.70 features without bumping the declared `rust-version`.
- **clippy must pass with zero warnings** — CI enforces `-D warnings` on `--all-targets --all-features`.
- **`examples/output/`, `examples/*.wasm`, `examples/*.html`, and `plan/` are gitignored.** Don't try to commit generated artifacts or local notes.

---

## Examples

The `examples/` directory holds both Rust **driver programs** and Python **input files**:

**Driver programs (`.rs`):**

- `simple_compiler.rs` — minimal single-source compilation
- `advanced_compiler.rs` — full-featured driver (used by `just compile`/`just optimize`), supports `--metadata`, `--html`, and `--js` (wrap every export for the JavaScript loader and write `waspy-loader.js` beside the module)
- `multi_file_compiler.rs` — merge multiple files into one module
- `project_compiler.rs` — compile a project directory
- `typed_demo.rs` — type system demonstration
- `verbose_debug_demo.rs` — verbosity/logging demonstration
- `plugin_test.rs`, `html_test.rs` — require the `wasm-plugin` feature

**Python inputs (`.py`):** `typed_demo.py`, `basic_operations.py`, `calculator.py`, `control_flow.py`, `builtins.py`, plus `test_*.py` files exercising each stdlib module's constants (`test_math.py`, `test_re.py`, `test_datetime.py`, `test_os.py`, `test_sys.py`, `test_logging.py`, `stdlib_all_modules.py`, …), data-structure samples (`set_example.py`, `tuple_example.py`, `range_example.py`, `bytes_example.py`), and `async_pipeline.py` (`asyncio`, in the runtime gate), and the web programs the browser gate runs against Pyodide: `js_bridge_demo.py`, `js_promises_demo.py`, `dom_demo.py`, `events_demo.py`, `fetch_demo.py`, `canvas_demo.py`, `animation_demo.py`, `image_demo.py` (which also edits pixels in place through a `bytearray`), and `webgl_demo.py`.

Use these for testing. `just examples` runs the full driver suite.
