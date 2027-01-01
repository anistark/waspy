# Waspy Justfile
# Install just with: cargo install just

# Get version from Cargo.toml
version := `grep -m 1 'version = ' Cargo.toml | cut -d '"' -f 2`

# Repository information
repo := `if git remote -v >/dev/null 2>&1; then git remote get-url origin | sed -E 's/.*github.com[:/]([^/]+)\/([^/.]+).*/\1\/\2/'; else echo "anistark/waspy"; fi`

# Default recipe to display help information
default:
    @just --list
    @echo "\nCurrent version: {{version}}"

# Build the project
build:
    cargo build --release

# Build examples
build-examples:
    cargo build --examples

# Run all examples
examples:
    @echo "Running simple compiler example..."
    cargo run --example simple_compiler
    
    @echo "\nRunning advanced compiler examples..."
    cargo run --example advanced_compiler examples/typed_demo.py
    cargo run --example advanced_compiler examples/typed_demo.py --metadata
    cargo run --example advanced_compiler examples/typed_demo.py --html
    
    @echo "\nRunning multi-file compiler example..."
    cargo run --example multi_file_compiler examples/output/combined.wasm examples/basic_operations.py examples/calculator.py
    
    @echo "\nRunning project compiler example..."
    cargo run --example project_compiler examples/calculator_project examples/output/project.wasm
    
    @echo "\nRunning type system demo..."
    cargo run --example typed_demo

# Run tests
test:
    cargo test --all-features

# Run the tests with a collection forced at every statement and freed memory
# overwritten, so a reference the collector cannot see reads garbage instead
# of surviving by luck. Run it after changing code generation.
test-gc-stress:
    WASPY_GC_STRESS=1 cargo test --all-features

# Format the code
format:
    @echo "Formatting code..."
    @cargo fmt --all

# Check formatting without making changes
format-check:
    @echo "Checking code formatting..."
    @cargo fmt --all -- --check

# Run clippy linter
lint:
    cargo clippy --all-targets --all-features -- -D warnings

# Build the docs-site playground: waspy compiled to wasm32 (without the
# Binaryen feature) plus its wasm-bindgen glue, into docs/src/playground/compiler/.
# Needs `rustup target add wasm32-unknown-unknown` and the wasm-bindgen CLI at
# the version pinned in playground/Cargo.toml. Not `--locked`: the lock file
# records waspy's own version and dependencies, so a release bump or a new
# dependency must update it rather than fail the build.
playground:
    #!/usr/bin/env bash
    set -euo pipefail
    want=$(sed -nE 's/^wasm-bindgen = "=([0-9.]+)"/\1/p' playground/Cargo.toml)
    have=$(wasm-bindgen --version 2>/dev/null | cut -d ' ' -f 2 || true)
    if [ "$have" != "$want" ]; then
      echo "wasm-bindgen CLI $want is required (found: ${have:-none})."
      echo "Install it with: cargo install wasm-bindgen-cli --version $want --locked"
      exit 1
    fi
    cargo build --release --target wasm32-unknown-unknown --manifest-path playground/Cargo.toml
    rm -rf docs/src/playground/compiler
    wasm-bindgen --target web --no-typescript --out-dir docs/src/playground/compiler --out-name waspy \
        playground/target/wasm32-unknown-unknown/release/waspy_playground.wasm
    ls -lh docs/src/playground/compiler

# Build the playground and serve the website at http://localhost:8000/waspy/playground/
playground-serve port="8000": playground
    just docs {{port}}

# Compile every playground example with the built bundle and check the
# answers against CPython
playground-verify:
    node scripts/verify_playground.mjs

# Lint the playground crate (it builds for wasm32 only)
playground-lint:
    cargo fmt --manifest-path playground/Cargo.toml -- --check
    cargo clippy --target wasm32-unknown-unknown --manifest-path playground/Cargo.toml -- -D warnings

# Fix lint issues automatically where possible
lint-fix:
    cargo clippy --all-targets --all-features --fix -- -D warnings

# Check if the crate is ready for publishing
check-publish:
    cargo publish --dry-run

# Create a GitHub release with an optional custom title
github-release title="":
    #!/usr/bin/env bash
    set -euo pipefail
    
    VERSION="{{version}}"
    # Use provided title or default if none provided
    TITLE="{{title}}"
    RELEASE_TITLE="${TITLE:-v$VERSION}"
    # A version with a pre-release part (1.0.0-rc.1) is a GitHub pre-release,
    # which does not become the repository's latest release.
    PRERELEASE=""
    case "$VERSION" in *-*) PRERELEASE="--prerelease" ;; esac
    
    echo "Creating GitHub release for v$VERSION..."
    git tag -a "v$VERSION" -m "Release v$VERSION"
    git push origin "v$VERSION"
    
    if command -v gh >/dev/null 2>&1; then
      echo "Creating GitHub release using the GitHub CLI..."
      gh release create "v$VERSION" --title "$RELEASE_TITLE" $PRERELEASE
    else
      ENCODED_TITLE=$(echo "$RELEASE_TITLE" | sed 's/ /%20/g')
      echo "GitHub CLI not found. Please install it or create the release manually at:"
      echo "https://github.com/{{repo}}/releases/new?tag=v$VERSION&title=$ENCODED_TITLE"
    fi

# Publish the crate to crates.io
publish: prepare-release
    cargo publish
    @just github-release

# Clean the project
clean:
    cargo clean
    rm -rf examples/output docs/_site || true

# Deep clean: build artifacts plus every generated example output (.wasm/.html)
clean-all: clean
    #!/usr/bin/env bash
    set -euo pipefail
    find examples -name "*.wasm" -delete
    find examples -name "*.html" -delete
    echo "Removed generated example artifacts."

# Compile every bundled example through the real driver (multi-file examples
# via their entry file), then run the end-to-end programs under Node and
# wasmtime. Fails on the first broken one.
verify-examples: verify-runtime
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p examples/output
    cargo build --quiet --example advanced_compiler
    for f in examples/*.py; do
      case "$(basename "$f")" in
        calculator.py) continue;;  # multi-file only: needs basic_operations.py (covered below)
      esac
      echo "== $f"
      cargo run --quiet --example advanced_compiler "$f" >/dev/null
    done
    echo "== examples/user_modules_app/main.py"
    cargo run --quiet --example advanced_compiler examples/user_modules_app/main.py >/dev/null
    echo "== examples/library_project/main.py"
    cargo run --quiet --example advanced_compiler examples/library_project/main.py >/dev/null
    echo "== examples/basic_operations.py + examples/calculator.py (multi-file)"
    cargo run --quiet --example multi_file_compiler examples/output/verify_combined.wasm \
        examples/basic_operations.py examples/calculator.py >/dev/null
    echo "== examples/calculator_project (project directory)"
    cargo run --quiet --example project_compiler examples/calculator_project \
        examples/output/verify_project.wasm >/dev/null
    echo ""
    echo "All examples compiled successfully."

# Run the end-to-end programs under real runtimes, not only the test harness.
# The integration suite asserts the same results with wasmi in-process; this
# asserts them under the engines a user ships against. Needs `node` and
# `wasmtime` on PATH.
verify-runtime:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "== building the end-to-end programs with their runtime checks"
    cargo run --quiet --example verify_runtime
    echo ""
    echo "== node"
    node scripts/verify_runtime_node.mjs
    echo ""
    echo "== wasmtime"
    python3 scripts/verify_runtime_wasmtime.py
    echo ""
    echo "Every end-to-end program answers correctly under both runtimes."

# The browser runtime gate: the same end-to-end programs, run in headless
# Chromium through the playground's WASI shim, each checked against Pyodide
# running the same Python in the same page (the reference for the web cards,
# which CPython cannot run). Installs tests/browser's pinned dependencies on
# first use; Chromium comes from `npx playwright install chromium` there.
browser-verify:
    #!/usr/bin/env bash
    set -euo pipefail
    echo "== building the end-to-end programs with their runtime checks"
    cargo run --quiet --example verify_runtime >/dev/null
    if [ ! -d tests/browser/node_modules ]; then
      (cd tests/browser && npm ci --no-audit --no-fund)
    fi
    echo "== chromium, against pyodide"
    node tests/browser/verify.mjs

# The standard-library talk, tests/notebook/stdlib-lessons.ipynb: what porting
# the standard library taught us, as slides whose demos run each program under
# CPython 3.13 and compiled by Waspy, side by side. Present it with RISE (the
# slideshow button, or Alt+R). Jupyter and RISE are installed on first use into
# target/notebook-venv. Needs python3.13, wasmtime, and cargo.
# Open the standard-library talk in Jupyter
notebook port="8888": _notebook-venv
    target/notebook-venv/bin/jupyter notebook --port={{port}} tests/notebook/stdlib-lessons.ipynb

# The executed copy, outputs and all, is written to target/notebook/.
# Run every cell of the notebook headless, failing on a cell that raises
notebook-test: _notebook-venv
    target/notebook-venv/bin/jupyter nbconvert --to notebook --execute \
        --ExecutePreprocessor.timeout=600 --output-dir target/notebook \
        tests/notebook/stdlib-lessons.ipynb

# A static copy of the slides, outputs included, for when a live kernel is not
# an option: target/notebook/stdlib-lessons.slides.html (reveal.js loads from a CDN).
# Build the standard-library talk as static slides
notebook-slides: _notebook-venv
    target/notebook-venv/bin/jupyter nbconvert --to slides --execute \
        --ExecutePreprocessor.timeout=600 --output-dir target/notebook \
        --TagRemovePreprocessor.remove_input_tags='["remove-input"]' \
        --SlidesExporter.reveal_scroll=True --SlidesExporter.reveal_theme=simple \
        --SlidesExporter.reveal_transition=fade \
        tests/notebook/stdlib-lessons.ipynb

_notebook-venv:
    #!/usr/bin/env bash
    set -euo pipefail
    venv=target/notebook-venv
    [ -x $venv/bin/python ] && $venv/bin/python -c "import notebook, jupyterlab_rise" 2>/dev/null && exit 0
    command -v python3.13 >/dev/null || { echo "python3.13 is required (the notebook's reference CPython)."; exit 1; }
    [ -x $venv/bin/python ] || python3.13 -m venv $venv
    $venv/bin/pip install --quiet --upgrade pip notebook jupyterlab_rise

# Compile-time and module-size baseline for the end-to-end programs, median
# of nine release-build runs each, optimized and unoptimized. Prints a table
# ready to paste into CHANGELOG.md. Report the machine alongside the numbers:
# they are wall clock, so they only mean anything next to the hardware.
benchmark:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --quiet --release --example benchmark
    echo "machine: $(uname -sm), $(sysctl -n machdep.cpu.brand_string 2>/dev/null || \
        grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | xargs || echo unknown)"
    echo ""
    ./target/release/examples/benchmark

# Install the website's npm dependencies (docs/package-lock.json)
docs-install:
    npm --prefix docs ci

# Eleventy + Tailwind; installs the npm dependencies on first run.
# Serve the website with live reload at http://localhost:8000/waspy/
docs port="8000":
    @[ -d docs/node_modules ] || just docs-install
    npm --prefix docs run dev -- --port={{port}}

# The playground needs its compiler too: run `just playground` first.
# Build the website into docs/_site/, as CI deploys it
docs-build:
    @[ -d docs/node_modules ] || just docs-install
    npm --prefix docs run build

# Generate rustdoc API documentation and open in browser
docs-rs:
    cargo doc --all-features --no-deps --open

# Check documentation build
docs-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --all-features --no-deps

# Complete development workflow: format, lint, build, and test
dev: format format-check lint build test
    @echo "Development checks completed successfully!"

# CI check - runs exactly what CI runs (format-check, lint, test, board-check)
ci: format-check lint test board-check
    @echo "CI checks completed successfully!"

# The development board tells the truth: every done feature on
# docs/src/_data/modules.json is backed by a passing test in
# tests/integration/board.rs, and no open feature's test passes yet. This is
# the command the 1.0 gate runs.
board-check:
    node scripts/board_check.mjs

# The recorded programs on other CPythons (every python3.13 or later on the
# PATH, or the ones named), reporting where an answer is not the recorded one
cpython-check *pythons:
    python3 scripts/cpython_check.py {{pythons}}

# Prepare for release: format, lint, build, test, and check if ready to publish
prepare-release: format format-check lint build test check-publish
    @echo "Release preparation completed successfully!"

# Compile a specific Python file to WebAssembly
compile file:
    @mkdir -p examples/output
    cargo run --example advanced_compiler {{file}}

# Compile a specific Python file and show size optimization
optimize file:
    @mkdir -p examples/output
    @echo "Compiling {{file}} with optimization..."
    @cargo run --example advanced_compiler {{file}} --metadata

# Compile multiple Python files to a single WebAssembly module
compile-multi output file1 file2:
    @mkdir -p examples/output
    cargo run --example multi_file_compiler {{output}} {{file1}} {{file2}}

# Compile a Python project directory to WebAssembly
compile-project dir output="examples/output/project.wasm":
    @mkdir -p examples/output
    @echo "Compiling project {{dir}} to {{output}}..."
    @cargo run --example project_compiler {{dir}} {{output}}

# Run the type system demo
run-typed-demo:
    @mkdir -p examples/output
    @echo "Running type system demo..."
    @cargo run --example typed_demo

# Create necessary directory structure for a new example
setup-example name:
    @mkdir -p examples/output
    @echo "Setting up a new example: {{name}}"
    @touch examples/{{name}}.rs
    @touch examples/{{name}}.py
    @echo "Created example files:\n- examples/{{name}}.rs\n- examples/{{name}}.py"
    @echo "Don't forget to add the new example to the justfile and the integration tests!"
