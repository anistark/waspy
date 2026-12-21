use crate::core::errors::{unsupported_feature, WaspyError};
use crate::ir::{IRExpr, IRType, MethodKind};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

/// WASM global holding the pending exception's type code, 0 when none.
pub const EXC_TYPE_GLOBAL: u32 = 2;

/// WASM global counting user-function calls on the stack below the current
/// frame, so a propagating exception can tell whether it is about to escape
/// the program (and must trap) or is returning into a caller that will check.
pub const CALL_DEPTH_GLOBAL: u32 = 3;

/// Number of scratch/temporary locals reserved for intermediate calculations
/// (pointer/index bookkeeping, search loops, type coercion, ...). Reserved
/// per-function in `compile_function` after params and named locals, so these
/// indices never alias real variables. Keep this >= the largest `temp_local + N`
/// offset emitted anywhere in the compiler.
pub const SCRATCH_LOCALS: u32 = 48;

/// Locals reserved per function for a value that has to survive the emission of
/// nested expressions: the receiver of a virtual call while its arguments are
/// emitted, and the block a collection literal is being built into while its
/// elements are. Nested emission is arbitrary codegen over the scratch run, so
/// such a value cannot live there; and a nested user (a literal inside a
/// literal, a virtual call in an argument) must not reuse the outer one's slot,
/// hence one per nesting level. Being locals, they are private to each
/// activation, which is what keeps a recursive call from overwriting them.
/// Nesting deeper than this is a compile error, not a wrong answer.
pub const HELD_LOCALS: u32 = 64;

/// The f64 counterpart of [`HELD_LOCALS`], for a float that must survive the
/// emission of nested expressions (the value an `in` test searches for).
pub const HELD_F64_LOCALS: u32 = 16;

/// Held 64-bit integer slots, for the hashes and probe perturbations a set
/// works in (CPython's are 64-bit, and a set's order follows from them).
pub const HELD_I64_LOCALS: u32 = 12;

/// The synthesized function that evaluates module-level definitions once, in
/// source order, into their globals. See `compile_ir_module`.
pub const MODULE_INIT_FN: &str = "__module_init";

/// Index of the first WASM global holding a module-level definition; the
/// globals below it are the runtime's own (the end of the heap,
/// StopIteration, the pending exception's class, call depth, the pending
/// exception, and the allocator's and collector's state, `compiler::gc`).
pub const FIRST_MODULE_GLOBAL: u32 = crate::compiler::gc::RUNTIME_GLOBALS;

/// Where the runtime heap starts: every collection, instance, and runtime
/// string is an `__alloc` block from here up. Sits above the string (from 0)
/// and bytes (from 32768) regions so nothing allocated overlaps them. (The
/// 65536..131072 range was once a fixed object-instance region and later held
/// compile-time collection templates; both are gone, so it is unused space.)
pub const COLLECTION_HEAP_BASE: u32 = 131072;

/// Bytes reserved at the start of every collection region for its header: the
/// element/entry count (an `i32` at offset 0), the capacity in elements/entries
/// (an `i32` at [`COLLECTION_CAP`]), and a pointer to the block holding the
/// elements themselves (an `i32` at [`COLLECTION_DATA`]), plus a pad word that
/// keeps the block that follows 8-byte aligned.
///
/// The elements live *behind a pointer* so that growing a collection does not
/// move the collection: `append` reallocates the data block and stores the new
/// pointer in the header, and every alias, a caller's variable, an element of
/// another collection, a field, keeps seeing the same header and therefore the
/// grown contents. A freshly built collection puts its data block immediately
/// after the header, so construction still writes at compile-time addresses.
pub const COLLECTION_HEADER: u32 = 16;

/// Offset of the capacity word inside a collection header. A region whose
/// capacity reads as 0 (or below its own length) is treated as full, so a
/// collection built without a capacity is copied on the next append rather than
/// trusted, the conservative direction.
pub const COLLECTION_CAP: u32 = 4;

/// Offset of the data-block pointer inside a collection header. Element `i`
/// lives at `load(region + COLLECTION_DATA) + i*COLLECTION_SLOT`, never at a
/// fixed offset from the region itself.
pub const COLLECTION_DATA: u32 = 8;

/// Bytes per collection element slot. Wide enough to hold an `f64` without loss,
/// so float elements round-trip exactly; narrower values (i32 ints/bools,
/// interned string/bytes offsets, collection pointers) occupy the low 4 bytes
/// and ignore the high 4. List/tuple/set element `i` lives at
/// `data + i*COLLECTION_SLOT`, where `data` is the region's
/// [`COLLECTION_DATA`] pointer; a dict entry is two consecutive slots (key then
/// value), so entry `i` starts at `data + i*2*COLLECTION_SLOT`. Slots sit at 4-byte (not 8-byte)
/// alignment, which WASM permits: alignment in a load/store is only an
/// optimization hint and never affects correctness.
pub const COLLECTION_SLOT: u32 = 8;

/// Byte stride between consecutive dict entries (a key slot plus a value slot).
pub const DICT_ENTRY: u32 = COLLECTION_SLOT * 2;

/// Name of the companion local that holds the length of a string/bytes local.
/// A string/bytes value is an `(offset, length)` pair but a WASM local holds a
/// single word, so the offset lives in the named local and the length in this
/// companion. See the string/bytes handling in assignment and variable reads.
/// The nearest class that both `a` and `b` are or inherit from, walking the
/// single-inheritance chain `base_of` describes. `None` when the chains share
/// no class.
/// CPython's C3 linearization of a class with these bases, each given with
/// its own linearization. `None` when no consistent order exists (CPython's
/// "Cannot create a consistent method resolution order" `TypeError`).
pub fn c3_linearization(name: &str, bases: &[(String, Vec<String>)]) -> Option<Vec<String>> {
    let mut sequences: Vec<Vec<String>> = bases.iter().map(|(_, mro)| mro.clone()).collect();
    sequences.push(bases.iter().map(|(b, _)| b.clone()).collect());
    let mut out = vec![name.to_string()];
    loop {
        sequences.retain(|s| !s.is_empty());
        if sequences.is_empty() {
            return Some(out);
        }
        // The first head that appears in no other sequence's tail.
        let head = sequences.iter().map(|s| s[0].clone()).find(|candidate| {
            sequences
                .iter()
                .all(|s| !s[1..].iter().any(|c| c == candidate))
        })?;
        for s in &mut sequences {
            if s[0] == head {
                s.remove(0);
            }
        }
        out.push(head);
    }
}

pub fn common_class_base(
    a: &str,
    b: &str,
    base_of: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let mut ancestors = Vec::new();
    let mut current = Some(a.to_string());
    while let Some(name) = current {
        current = base_of(&name);
        ancestors.push(name);
    }
    let mut current = Some(b.to_string());
    while let Some(name) = current {
        if ancestors.contains(&name) {
            return Some(name);
        }
        current = base_of(&name);
    }
    None
}

/// Whether a value of type `ty` can be, or hold, an instance of one of
/// `classes`.
fn type_reaches(ty: &IRType, classes: &HashSet<String>) -> bool {
    match ty {
        IRType::Class(name) => classes.contains(name),
        IRType::List(inner)
        | IRType::Set(inner)
        | IRType::VarTuple(inner)
        | IRType::Optional(inner)
        | IRType::Generator(inner) => type_reaches(inner, classes),
        IRType::Dict(key, value) => type_reaches(key, classes) || type_reaches(value, classes),
        IRType::Tuple(members) | IRType::Union(members) => {
            members.iter().any(|m| type_reaches(m, classes))
        }
        // A closure holds whatever it captured.
        IRType::Callable { .. } => true,
        _ => false,
    }
}

pub fn strlen_local_name(name: &str) -> String {
    format!("__strlen_{name}")
}

/// Name of a per-comprehension helper local, indexed by comprehension nesting
/// depth (`res` result pointer, `widx` write index, `cap` capacity, `elem`
/// tuple-unpack scratch, and for set comprehensions `mask`/`hidx`/`bkt` hash
/// probing state). Reserved during the local-allocation scan; sibling
/// comprehensions at the same depth share them safely because their
/// evaluations never overlap.
pub fn comp_local_name(role: &str, depth: u32) -> String {
    format!("__comp_{role}_{depth}")
}

/// Name of a per-generator helper local of a comprehension (`ptr`/`idx`/`len`
/// iterator state), indexed by comprehension depth and generator position.
pub fn comp_gen_local_name(role: &str, depth: u32, gen: usize) -> String {
    format!("__comp_{role}_{depth}_{gen}")
}

/// Local variable
#[derive(Clone)]
pub struct LocalInfo {
    pub index: u32,
    pub var_type: IRType,
}

/// The prefix of the hidden field saying an instance's own value of a class
/// variable's name was assigned.
pub const ASSIGNED_FLAG: &str = "<assigned>";

/// Branch targets for an enclosing loop, used to lower `break`/`continue`.
///
/// Each field records the value of [`CompilationContext::block_depth`] captured
/// immediately after the target frame was opened. A branch emitted at the
/// current depth `c` reaches that frame with `Br(c - level)`, so `break` targets
/// the loop's outer block and `continue` targets an inner block wrapped around
/// the loop body (whose end falls through to the iterator step).
#[derive(Clone, Copy)]
pub struct LoopContext {
    pub break_level: u32,
    pub continue_level: u32,
}

/// Function
pub struct FunctionInfo {
    pub index: u32,
    pub param_types: Vec<IRType>,
    pub return_type: IRType,
}

/// Class information for instantiation and method dispatch
pub struct ClassInfo {
    pub name: String,
    /// Immediate base class, if any (`object` doesn't count). A subclass lays
    /// its base's fields out as a prefix (same offsets) and appends its own, so
    /// a base method reading `self.x` works unchanged on a subclass instance.
    pub base: Option<String>,
    /// Small integer identifying this class at runtime. Stamped into the tag
    /// word at offset 0 of every instance by `__alloc_obj`, and compared by
    /// `isinstance`. Ids start at 1 so zeroed memory never matches a class.
    pub class_id: i32,
    /// The method resolution order: the class, then its bases in CPython's C3
    /// linearization (`object` left out). Attribute and method lookup,
    /// `isinstance`, and `super()` all follow it.
    pub mro: Vec<String>,
    pub methods: HashMap<String, u32>, // method_name -> function_index
    /// Which class textually defines each method. For an inherited method this
    /// names the base, so the `Owner::method` qualified lookup (parameter and
    /// return types) resolves even though `Sub::method` was never registered.
    pub method_owner: HashMap<String, String>,
    /// How each method binds its first argument (`@staticmethod`,
    /// `@classmethod`, `@property`, or a plain instance method). Call sites and
    /// attribute reads dispatch on this. Property setters are absent here —
    /// they live in `property_setters`, keyed by the same name as the getter.
    pub method_kinds: HashMap<String, MethodKind>,
    /// Property setters: property name -> (function index, defining class).
    /// The defining class resolves the `Owner::name::setter` qualified lookup
    /// for the setter's parameter types.
    pub property_setters: HashMap<String, (u32, String)>,
    pub field_offsets: HashMap<String, u64>, // field_name -> byte_offset
    pub field_types: HashMap<String, IRType>, // field_name -> value type (f64 vs i32)
    pub class_var_values: HashMap<String, IRExpr>, // class-level var name -> initializer
    /// The class along the MRO whose body defines each class variable.
    pub class_var_owner: HashMap<String, String>,
    pub instance_size: u32, // size of instance in bytes
}

/// WASM function indices of the file-I/O helpers over WASI. Present only
/// when the module actually uses file operations; the helpers and their WASI
/// imports are emitted solely in that case, so modules without file I/O keep
/// instantiating with an empty import object.
#[derive(Clone, Copy)]
pub struct FileIoImports {
    /// `open(path_ptr, path_len, flags) -> fd`, raising CPython's `OSError`
    /// subclass on failure.
    pub open: u32,
    /// `read(fd, buf_ptr, len) -> bytes_read` (0 = EOF, <0 error).
    pub read: u32,
    /// `write(fd, buf_ptr, len) -> bytes_written` (<0 error).
    pub write: u32,
    /// `close(fd) -> status` (0 = ok).
    pub close: u32,
}

/// The element types, value first, when `value` is a collection whose
/// elements a reader of `slot` would read at a different type: a `List[str]`
/// passed as a `List[int]` answered with the string's offset. The elements
/// cannot be converted where they sit, so even an int into a float collection
/// (a narrower slot) counts. Where either side's elements are not known, or
/// differ only between classes (checked by `class_mismatch`), there is
/// nothing to say.
fn element_mismatch(value: &IRType, slot: &IRType) -> Option<(IRType, IRType)> {
    fn element(value: &IRType, slot: &IRType) -> Option<(IRType, IRType)> {
        let open = |t: &IRType| matches!(t, IRType::Unknown | IRType::Any);
        if open(value) || open(slot) || value == slot {
            return None;
        }
        match (value, slot) {
            (IRType::Class(_), IRType::Class(_)) => None,
            // A bool is an int with a word of 0 or 1.
            (IRType::Bool, IRType::Int) => None,
            (IRType::None, IRType::Optional(_)) => None,
            (v, IRType::Optional(s)) if v == s.as_ref() => None,
            (v, s) if is_collection(v) && is_collection(s) => element_mismatch(v, s),
            (v, s) => Some((v.clone(), s.clone())),
        }
    }
    fn is_collection(t: &IRType) -> bool {
        matches!(
            t,
            IRType::List(_)
                | IRType::Set(_)
                | IRType::Dict(..)
                | IRType::Tuple(_)
                | IRType::VarTuple(_)
        )
    }
    match (value, slot) {
        (IRType::List(v), IRType::List(s))
        | (IRType::Set(v), IRType::Set(s))
        | (IRType::VarTuple(v), IRType::VarTuple(s))
        | (IRType::List(v), IRType::VarTuple(s)) => element(v, s),
        (IRType::Dict(vk, vv), IRType::Dict(sk, sv)) => element(vk, sk).or_else(|| element(vv, sv)),
        (IRType::Tuple(v), IRType::Tuple(s)) if v.len() == s.len() => {
            v.iter().zip(s).find_map(|(v, s)| element(v, s))
        }
        (IRType::Tuple(v), IRType::VarTuple(s)) => v.iter().find_map(|v| element(v, s)),
        (IRType::Optional(v), IRType::Optional(s)) => element_mismatch(v, s),
        (v, IRType::Optional(s)) => element_mismatch(v, s),
        _ => None,
    }
}

/// Compiled Local variables and function types
pub struct CompilationContext {
    /// Each lifted lambda's parameter name and returned expression, keyed by
    /// the synthesized `__lambda_N` name.
    ///
    /// The finalize pass replaces every `Lambda` with a `ClosureMake` before
    /// code generation runs, so a call site can no longer see what the lambda
    /// computes. `sorted(seq, key=...)` needs exactly that to know what type
    /// the key produces, and therefore how to compare two of them.
    pub lambda_bodies: HashMap<String, (String, crate::ir::IRExpr)>,
    /// Each method's parameter defaults (`Class::method`, the implicit first
    /// parameter included), which a call that leaves them out is given.
    pub method_defaults: HashMap<String, Vec<Option<crate::ir::IRExpr>>>,
    /// Each method's parameter names (`Class::method`, the implicit first
    /// parameter included), which keyword arguments are placed by.
    pub method_params: HashMap<String, Vec<String>>,
    pub locals_map: HashMap<String, LocalInfo>,
    pub local_count: u32,
    pub function_map: HashMap<String, FunctionInfo>,
    pub class_map: HashMap<String, ClassInfo>,
    /// Imported user-written modules: binding name in this namespace (the
    /// module name, or its `import mod as m` alias) -> real module name. A
    /// user module's functions/classes/constants are statically linked into
    /// this single WASM module, so `mod.f(...)` resolves to the merged `f`.
    pub user_modules: HashMap<String, String>,
    /// `from mod import name as alias` bindings for user modules:
    /// alias -> real (merged) function or class name.
    pub import_aliases: HashMap<String, String>,
    /// `from <stdlib module> import name [as alias]`: alias -> (module, name),
    /// so the name reads and calls through the module.
    pub stdlib_imports: HashMap<String, (String, String)>,
    /// Virtual method dispatch, by `Class::method`: the column the method takes
    /// in the vtable for that class's hierarchy, and the `call_indirect` type
    /// index its implementations share. A method is here only when some class
    /// of the hierarchy overrides another's definition of it, so a program with
    /// no overrides emits no table and every call stays direct.
    pub virtual_slots: HashMap<String, (u32, u32)>,
    /// Table index of vtable row 0. The rows share table 0 with the closure
    /// dispatch slots, which occupy the indices below this.
    pub vtable_base: u32,
    /// Columns per row, so row `c` starts at `vtable_base + c * vtable_stride`.
    pub vtable_stride: u32,
    /// The vtable's own entries (function indices), row-major, so a call site
    /// can ask what a column can reach without the table section.
    pub vtable_entries: Vec<u32>,
    /// Locals an item assignment (`c[k] = v`) holds its container and key in
    /// while the key and the value are emitted. See `IRStatement::IndexAssign`.
    pub assign_container_local: u32,
    pub assign_key_local: u32,
    pub assign_key_f64_local: u32,
    /// Base index of this function's run of [`HELD_LOCALS`] slots.
    pub held_local_base: u32,
    /// How many held slots are in use, which picks the next one. A `Cell`
    /// because expression codegen holds `&CompilationContext`.
    pub held_depth: Cell<u32>,
    /// Indices of this function's [`HELD_F64_LOCALS`] f64 held slots, and how
    /// many are in use.
    pub held_f64_locals: Vec<u32>,
    pub held_f64_depth: Cell<u32>,
    /// `@functools.singledispatch` tables, keyed by the base function's name:
    /// (registered type, implementation function name) in registration
    /// order. Call codegen picks the arm matching the first argument's static
    /// type and falls back to the base function itself.
    pub dispatch_tables: HashMap<String, Vec<(IRType, String)>>,
    /// The module each class imported from another file belongs to, for its
    /// `repr` (`<class 'shapes.Square'>`); a class absent is `__main__`'s.
    pub class_modules: HashMap<String, String>,
    /// File-I/O host import indices; `Some` only when the module uses file
    /// operations (an `open()` call somewhere in its IR).
    pub file_io: Option<FileIoImports>,
    /// Module-level definitions that live in a WASM global rather than being
    /// inlined at every read: name -> global index. Every definition that is
    /// not a plain constant is one, because inlining it made each read a new
    /// object (`G.append(2); len(G)` answered 1) and re-ran its initializer.
    pub module_global_index: HashMap<String, u32>,
    /// The type each module global's initializer produced, recorded while
    /// `__module_init` is compiled, which happens before any other function.
    pub module_global_types: HashMap<String, IRType>,
    /// True while `__module_init` is being compiled: an assignment to a module
    /// global there stores the global instead of creating a local.
    pub in_module_init: bool,
    /// Whether a module's start runs top-level statements (`ir::toplevel`):
    /// there a global can be assigned more than once, and a statement reads
    /// one at the type its first assignment gave it, so the scan records each
    /// global's type as it goes and a later assignment keeps it.
    pub start_runs: bool,
    /// The standard-library functions written in Python whose untyped
    /// parameters take each call's types (`ir::pystdlib`), with their
    /// declared parameter types (`Unknown` where a call decides). A call is
    /// compiled as a call of the instance for its arguments' types.
    pub generic_functions: HashMap<String, Vec<IRType>>,
    /// Likewise the classes whose `__init__` takes untyped parameters, with
    /// `__init__`'s parameter types after `self`, and the methods that take
    /// untyped parameters, keyed `(class, method)`.
    pub generic_classes: HashMap<String, Vec<IRType>>,
    pub generic_methods: HashMap<(String, String), Vec<IRType>>,
    /// The names the function being compiled declares `global`: assigning one
    /// stores into its module global instead of making a local.
    pub declared_globals: HashSet<String>,
    /// Module-level variables, by name -> (declared type, initializer). Read
    /// references to these are inlined by emitting the initializer expression.
    pub module_vars: HashMap<String, (Option<IRType>, IRExpr)>,
    pub temp_local: u32,     // For temporary calculations (i32 scratch)
    pub temp_local_f64: u32, // Single f64 scratch local (operand juggling for coercions)
    /// Second f64 scratch local. Needed where two f64 values must be live at
    /// once, e.g. indexing a float-keyed *and* float-valued dict: the key needle
    /// sits here while the looked-up value uses `temp_local_f64`.
    pub temp_local_f64_2: u32,
    /// Third f64 scratch local. The float power helper needs base, exponent,
    /// and an accumulating result live at once.
    pub temp_local_f64_3: u32,
    /// Sequence counter for `for` loops, advanced in identical pre-order by the
    /// local-allocation scan and by codegen so each loop reuses the iterator
    /// helper locals (`__iter_*_{n}`) reserved for it. Reset per function.
    pub for_loop_seq: u32,
    /// Number of WASM structured-control frames (`block`/`loop`/`if`) currently
    /// open at the codegen point. Bumped around the body of each construct that
    /// can wrap a `break`/`continue` and unwound on the matching `end`. Combined
    /// with `loop_stack` it yields the relative branch depth for loop control.
    /// Reset per function.
    pub block_depth: u32,
    /// Stack of enclosing loops (innermost last). Empty outside any loop; a
    /// `break`/`continue` with an empty stack is a compile error (Python would
    /// raise `SyntaxError`). Reset per function.
    pub loop_stack: Vec<LoopContext>,
    /// The handlers enclosing the current codegen point, innermost last: the
    /// name `except ... as` binds (if any) and the local holding the code of
    /// the exception it caught, which a bare `raise` (or `raise name`)
    /// raises again.
    pub reraise_codes: Vec<(Option<String>, u32, u32)>,
    /// Handler nesting depth during the local-allocation scan, which reserves
    /// one caught-code local per depth.
    pub except_scan_depth: u32,
    /// Comprehension nesting depth at the current codegen point. A
    /// comprehension's helper locals (`__comp_*_{d}` / `__comp_*_{d}_{g}`)
    /// are indexed by this depth, reserved during the local-allocation scan;
    /// sibling comprehensions at the same depth safely share them because
    /// their evaluations never overlap in time. Also consulted (like
    /// `loop_stack`) to decide whether a collection literal must be copied out
    /// of its compile-time template region: inside a comprehension loop the
    /// template is rebuilt per iteration. A `Cell` because expression codegen
    /// holds `&CompilationContext`. Reset per function.
    pub comp_depth: Cell<u32>,
    /// Frames opened by expression codegen around a nested expression (the
    /// arms of a conditional expression, the right operand of `and`/`or`, a
    /// comprehension's loops and filters), which `block_depth` cannot count
    /// because expression codegen holds `&CompilationContext`. An exception
    /// raised inside one branches out through them to its `try`.
    pub expr_block_depth: Cell<u32>,
    /// Set just before emitting an expression whose only use is its number (a
    /// comparison's operand, a `math` function's argument, an argument of a
    /// standard-library class), which an int then converts into the float
    /// expected with the answer CPython gives. The next `emit_expr` takes it,
    /// so the expressions inside the operand are checked as usual.
    pub numeric_operand: Cell<bool>,
    /// Set just before emitting an expression tested for truth (an `if`'s or
    /// a `while`'s condition, a filter, an operand of `and` / `or`), where a
    /// JavaScript value is as true as the value Pyodide hands over, rather
    /// than converted to a bool as a store into a `bool` place does (which
    /// `null` or an array is not). The next `emit_expr` takes it.
    pub truth_test: Cell<bool>,
    /// WASM function index of the runtime bump allocator `__alloc(size) -> ptr`.
    /// Emitted after all user functions/methods, so callers (e.g. string/bytes
    /// concatenation) reference it by this index. Set during module assembly.
    pub alloc_func_index: u32,
    /// Whether anything compiled so far allocates. A module that never does
    /// carries no allocator and no collector.
    pub alloc_used: Cell<bool>,
    /// The locals of the function being compiled that the root stack is
    /// worked through: its frame's offset, the end of the frame's slots
    /// (where its temporaries start), and a spare word. See `compiler::gc`.
    pub rs_frame_local: u32,
    pub rs_temps_local: u32,
    pub rs_spare_local: u32,
    /// The functions of the program that return a reference, by WASM index.
    pub returns_reference: std::rc::Rc<HashSet<u32>>,
    /// Each class that can reach an object with a finalizer through its
    /// fields, the classes with a `__del__` themselves included. Empty when
    /// no class of the module has one.
    pub finalizer_reach: HashSet<String>,
    /// Set while a statement is compiled, when it may have dropped the last
    /// reference to an object with a finalizer.
    pub dropped_finalizable: Cell<bool>,
    /// Set while a statement is compiled, when it handled a value that can
    /// be or hold an object with a finalizer. A statement that stores, and
    /// did, may have overwritten the last reference to one.
    pub touched_finalizable: Cell<bool>,
    /// The same for the function being compiled as a whole: something in it
    /// may drop such a reference, so its exit checks.
    pub function_drops: Cell<bool>,
    /// WASM function index of `__alloc_obj(size, class_id) -> ptr`, which
    /// allocates an instance and stamps its class id into the tag word at
    /// offset 0. A separate helper (rather than inline stamping) keeps the
    /// instantiation sequence stack-only, so nested instantiations compose
    /// without touching any scratch local. Set during module assembly.
    pub alloc_obj_func_index: u32,
    /// WASM function index of `__i32_to_str(value) -> offset`, which renders an
    /// i32 as its decimal digits in a fresh `__alloc` blob (`[len][digits][nul]`,
    /// offset past the prefix) — the runtime half of `str(int)`. Set during
    /// module assembly.
    pub i32_to_str_func_index: u32,
    /// Funcref-table slot of each lifted lambda function, keyed by its
    /// `__lambda_{n}` name. `ClosureMake` stamps the slot into the closure
    /// environment's first word; `call_indirect` dispatches through it. Set
    /// during module assembly.
    pub lambda_slots: HashMap<String, u32>,
    /// Type-section index of the closure-call signature with zero user
    /// parameters (`(env: i32) -> i32`); arity `a`'s signature sits at
    /// `closure_type_base + a`. `None` when the module has no lambdas (no
    /// table is emitted). Set during module assembly.
    pub closure_type_base: Option<u32>,
    /// Largest user-parameter count across the module's lambdas; a closure
    /// call site with more arguments than this has no matching signature and
    /// falls back to yielding 0.
    pub closure_max_arity: u32,
    /// The type index of each function signature the module defines, keyed by
    /// its WASM parameter and result types. A call through a closure value
    /// whose static type names its signature uses the exact type, so a closure
    /// taking or returning a float is called at its real width.
    pub signature_types: HashMap<(Vec<wasm_encoder::ValType>, wasm_encoder::ValType), u32>,
    /// What each closure cell of the function being compiled holds, keyed by
    /// the local that holds the cell's pointer. Learned from the first store
    /// (or, in a lifted function, from what its creator stored), so a captured
    /// float is kept at its width and a captured string keeps its length.
    pub cell_types: RefCell<HashMap<String, IRType>>,
    /// The closures the function being compiled creates and the cells each
    /// captures, resolved against `cell_types` once its body is compiled.
    pub pending_captures: RefCell<Vec<(String, Vec<String>)>>,
    /// The type of each cell a lifted function reads out of its environment,
    /// keyed by the lifted function and then by the cell's local. Filled when
    /// the function that creates the closure is compiled, which is always
    /// before the lifted function itself.
    pub capture_types: HashMap<String, HashMap<String, IRType>>,
    /// The function's held i64 locals (see [`HELD_I64_LOCALS`]) and how many
    /// are taken; every local index in `i64_locals` is declared as an i64.
    pub held_i64_locals: Vec<u32>,
    pub held_i64_depth: Cell<u32>,
    pub i64_locals: HashSet<u32>,
    /// The runtime helpers (see `compiler::runtime`) code generation has called
    /// so far, in the order their function indices were handed out, from
    /// `helper_base` up. They are built and appended once every function is
    /// compiled, so a module carries only the helpers it uses.
    pub helpers: RefCell<Vec<crate::compiler::runtime::Helper>>,
    /// The function index of each WASI import the module makes.
    pub wasi: HashMap<crate::compiler::host::Wasi, u32>,
    /// The function index of each JavaScript bridge import, when the module
    /// uses the bridge (`compiler::js`).
    pub js: HashMap<crate::compiler::js::JsImport, u32>,
    /// The `wasi:http` imports (`compiler::http`), when the module makes requests.
    pub http: HashMap<crate::compiler::http::HttpImport, u32>,
    pub helper_base: u32,
    /// True while compiling an `__init__` method. Its `return` paths (explicit
    /// bare `return` and the implicit fall-through) yield `self` (local 0)
    /// instead of the usual 0, so `ClassName(...)` receives the instance
    /// pointer directly as the constructor call's result. Set per function in
    /// `compile_function`.
    pub return_self: bool,
    /// Name of the class whose method is currently being compiled, if any.
    /// `super().method(...)` resolves the base class through this.
    pub current_class: Option<String>,
    /// Whether the method being compiled is a classmethod, whose first
    /// argument is the id of the class it was called on.
    pub in_classmethod: bool,
    /// `Class::method` of every method taking `*args` or `**kwargs`.
    pub starred_methods: std::collections::HashSet<String>,
    /// Resolved return type of the function currently being compiled.
    /// `raise StopIteration` returns the matching default value (f64 0.0 vs
    /// i32 0) after setting the stop flag. Set per function in
    /// `compile_function`.
    pub current_return_type: IRType,
    /// Name of the function currently being compiled, used to locate the
    /// errors reported through [`CompilationContext::report`]. Set per
    /// function in `compile_function`.
    pub current_function: Option<String>,
    /// Block depth of each enclosing `try` body's exception block, innermost
    /// last. A `raise` (or a call that returns with an exception pending)
    /// branches to the innermost one, which lands on that `try`'s handler
    /// dispatch; with the stack empty the exception leaves the function
    /// instead. Reset per function, and popped before the handlers are
    /// compiled so an exception raised inside a handler is not caught by its
    /// own `try`.
    pub try_stack: Vec<u32>,
    /// WASM indices of the functions that can raise, directly or through
    /// something they call. Calls to anything else need no exception check, so
    /// a program that never raises compiles to exactly what it did before.
    pub can_raise: std::collections::HashSet<u32>,
    /// Whether the function being compiled is one of `can_raise`, so an
    /// exception it raises reaches callers that look for it. Code that only
    /// some functions can reach raising (a loop's check that its collection
    /// changed) traps in one that is not, rather than strand the exception.
    pub current_raises: bool,
    /// What each loop variable of the function being scanned binds, where
    /// the scan can tell (the variable itself is typed when it is bound): an
    /// empty collection the loop appends it to takes that element type.
    pub loop_elements: std::collections::HashMap<String, IRType>,
    /// Whether the local scan is running, when a variable bound later in the
    /// statement (a comprehension's) may not be typed yet: a check that
    /// needs every type waits for code generation then.
    pub scanning: std::cell::Cell<bool>,
    /// Errors found during code generation.
    ///
    /// Codegen runs behind a shared `&CompilationContext` and its emit
    /// functions return the expression's type, not a `Result`, so a construct
    /// it cannot generate code for (a method on a receiver kind with no method
    /// support, above all) used to have no way to say so and could only emit a
    /// trap. Reporting into this sink turns those into real compile errors:
    /// the emitted code still traps, keeping the module valid and the stack
    /// balanced, but `compile_ir_module` fails with the collected errors
    /// instead of handing back a module that dies at runtime.
    pub errors: RefCell<Vec<WaspyError>>,
}

impl CompilationContext {
    /// Create a new compilation context
    pub fn new() -> Self {
        // Scratch locals are reserved per-function in `compile_function` (after
        // params and named locals are allocated), so nothing is reserved here.
        CompilationContext {
            lambda_bodies: HashMap::new(),
            method_defaults: HashMap::new(),
            method_params: HashMap::new(),
            locals_map: HashMap::new(),
            local_count: 0,
            function_map: HashMap::new(),
            class_map: HashMap::new(),
            user_modules: HashMap::new(),
            import_aliases: HashMap::new(),
            stdlib_imports: HashMap::new(),
            virtual_slots: HashMap::new(),
            vtable_base: 0,
            vtable_stride: 0,
            vtable_entries: Vec::new(),
            assign_container_local: 0,
            assign_key_local: 0,
            assign_key_f64_local: 0,
            held_local_base: 0,
            held_depth: Cell::new(0),
            held_f64_locals: Vec::new(),
            held_f64_depth: Cell::new(0),
            dispatch_tables: HashMap::new(),
            class_modules: HashMap::new(),
            file_io: None,
            module_vars: HashMap::new(),
            module_global_index: HashMap::new(),
            module_global_types: HashMap::new(),
            in_module_init: false,
            start_runs: false,
            generic_functions: HashMap::new(),
            generic_classes: HashMap::new(),
            generic_methods: HashMap::new(),
            declared_globals: HashSet::new(),
            temp_local: 0,
            temp_local_f64: 0,
            temp_local_f64_2: 0,
            for_loop_seq: 0,
            block_depth: 0,
            loop_stack: Vec::new(),
            reraise_codes: Vec::new(),
            except_scan_depth: 0,
            comp_depth: Cell::new(0),
            expr_block_depth: Cell::new(0),
            numeric_operand: Cell::new(false),
            truth_test: Cell::new(false),
            alloc_func_index: 0,
            alloc_used: Cell::new(false),
            rs_frame_local: 0,
            rs_temps_local: 0,
            rs_spare_local: 0,
            returns_reference: std::rc::Rc::new(HashSet::new()),
            finalizer_reach: HashSet::new(),
            dropped_finalizable: Cell::new(false),
            touched_finalizable: Cell::new(false),
            function_drops: Cell::new(false),
            alloc_obj_func_index: 0,
            i32_to_str_func_index: 0,
            lambda_slots: HashMap::new(),
            closure_type_base: None,
            closure_max_arity: 0,
            signature_types: HashMap::new(),
            wasi: HashMap::new(),
            js: HashMap::new(),
            http: HashMap::new(),
            cell_types: RefCell::new(HashMap::new()),
            pending_captures: RefCell::new(Vec::new()),
            capture_types: HashMap::new(),
            held_i64_locals: Vec::new(),
            held_i64_depth: Cell::new(0),
            i64_locals: HashSet::new(),
            helpers: RefCell::new(Vec::new()),
            helper_base: 0,
            return_self: false,
            current_class: None,
            in_classmethod: false,
            starred_methods: std::collections::HashSet::new(),
            temp_local_f64_3: 0,
            current_function: None,
            try_stack: Vec::new(),
            can_raise: std::collections::HashSet::new(),
            current_raises: false,
            loop_elements: std::collections::HashMap::new(),
            scanning: std::cell::Cell::new(false),
            errors: RefCell::new(Vec::new()),
            current_return_type: IRType::Unknown,
        }
    }

    /// Resolve a called or instantiated name through the module's
    /// `from mod import x as y` aliases. A real definition (function or
    /// class) of the name itself always wins over an alias.
    /// Record a code-generation error against the function being compiled.
    ///
    /// The caller still emits code (a trap, and whatever drops keep the stack
    /// balanced) so the module stays valid and the rest of the program is
    /// compiled, surfacing every such error in one run rather than one per
    /// compile. `compile_ir_module` fails once the whole module is walked.
    pub fn report(&self, message: impl Into<String>) {
        // The IR carries no source spans, so the function being compiled is
        // the finest location available; it goes in the message rather than an
        // `ErrorLocation`, which would have to invent a line number.
        let message = match &self.current_function {
            Some(name) => format!("{} (in function '{name}')", message.into()),
            None => message.into(),
        };
        // A construct the pre-pass and code generation both look at is
        // reported once.
        let error = unsupported_feature(message, None);
        let mut errors = self.errors.borrow_mut();
        let text = error.to_string();
        if !errors.iter().any(|e| e.to_string() == text) {
            errors.push(error);
        }
    }

    pub fn resolve_import_alias<'a>(&'a self, name: &'a str) -> &'a str {
        if self.function_map.contains_key(name) || self.class_map.contains_key(name) {
            return name;
        }
        self.import_aliases
            .get(name)
            .map(|s| s.as_str())
            .unwrap_or(name)
    }

    /// True if `sub` is `base` or reaches `base` by walking single-inheritance
    /// `base` links. Both must be known classes.
    pub fn is_class_or_subclass(&self, sub: &str, base: &str) -> bool {
        sub == base
            || self
                .class_map
                .get(sub)
                .is_some_and(|info| info.mro.iter().any(|c| c == base))
    }

    /// The nearest class that both `a` and `b` are or inherit from, or `None`
    /// when they share nothing but `object`.
    pub fn common_base(&self, a: &str, b: &str) -> Option<String> {
        // The first class along `a`'s MRO that `b` also is.
        match self.class_map.get(a) {
            Some(info) => info
                .mro
                .iter()
                .find(|c| self.is_class_or_subclass(b, c))
                .cloned(),
            None => common_class_base(a, b, |name| {
                self.class_map.get(name).and_then(|info| info.base.clone())
            }),
        }
    }

    /// The two class names when `value` holds an instance of a class that is
    /// neither `slot`'s class nor a subclass of it, looking through collection
    /// and optional types. A call on the slot dispatches from its static class,
    /// so such a value would run another class's method on itself (#128).
    pub fn class_mismatch(&self, value: &IRType, slot: &IRType) -> Option<(String, String)> {
        match (value, slot) {
            (IRType::Class(v), IRType::Class(s)) | (IRType::ClassRef(v), IRType::ClassRef(s)) => {
                (self.class_map.contains_key(v)
                    && self.class_map.contains_key(s)
                    && !self.is_class_or_subclass(v, s))
                .then(|| (v.clone(), s.clone()))
            }
            (IRType::List(v), IRType::List(s))
            | (IRType::VarTuple(v), IRType::VarTuple(s))
            | (IRType::List(v), IRType::VarTuple(s))
            | (IRType::Set(v), IRType::Set(s))
            | (IRType::Optional(v), IRType::Optional(s)) => self.class_mismatch(v, s),
            (v, IRType::Optional(s)) => self.class_mismatch(v, s),
            (IRType::Dict(vk, vv), IRType::Dict(sk, sv)) => self
                .class_mismatch(vk, sk)
                .or_else(|| self.class_mismatch(vv, sv)),
            (IRType::Tuple(v), IRType::Tuple(s)) if v.len() == s.len() => {
                v.iter().zip(s).find_map(|(v, s)| self.class_mismatch(v, s))
            }
            _ => None,
        }
    }

    /// Refuse storing `value` where `slot` is expected when it is an instance
    /// of an unrelated class (see [`class_mismatch`](Self::class_mismatch)).
    /// `what` names the store for the message, e.g. "list.append()".
    pub fn check_class_store(&self, value: &IRType, slot: &IRType, what: &str) {
        // An optional number is a cell, and a number is not: one would be
        // read as the other.
        let number = |t: &IRType| matches!(t, IRType::Int | IRType::Bool | IRType::Float);
        match (value, slot) {
            (IRType::Optional(v), s) if number(v) && number(s) => {
                self.report(format!(
                    "an {} is used where {} is expected ({what}), but Python would pass a None \
                     on. Hint: annotate the place Optional[{}], or test the value for None \
                     first and pass the number",
                    crate::type_to_string(value),
                    crate::compiler::operators::python_type_name(slot),
                    crate::compiler::operators::python_type_name(v),
                ));
                return;
            }
            (v, IRType::Optional(s)) if number(v) && number(s) => {
                self.report(format!(
                    "storing a {} where an {} is held is not supported here ({what}). Hint: \
                     assign it to a variable annotated Optional[{}] first",
                    crate::compiler::operators::python_type_name(v),
                    crate::type_to_string(slot),
                    crate::compiler::operators::python_type_name(s),
                ));
                return;
            }
            _ => {}
        }
        // An instance where a builtin value is expected would be read as one,
        // an optional place's value included.
        let held = |t: &IRType| match t {
            IRType::Optional(inner) => (**inner).clone(),
            other => other.clone(),
        };
        // What a coroutine's driver sends it is the one such store a pass
        // writes: the future it waited on, or None, into a field typed int in
        // a coroutine that awaits nothing and so never reads it.
        let sent = format!("'.{}'", crate::ir::generators::GEN_SENT_FIELD);
        let given = if what.ends_with(&sent) {
            value.clone()
        } else {
            held(value)
        };
        if let IRType::Class(c) = &given {
            let slot = &held(slot);
            let builtin = matches!(
                slot,
                IRType::List(_)
                    | IRType::Dict(..)
                    | IRType::Set(_)
                    | IRType::Tuple(_)
                    | IRType::VarTuple(_)
                    | IRType::String
                    | IRType::Bytes
                    | IRType::Int
                    | IRType::Float
                    | IRType::Bool
                    | IRType::Range
            );
            if builtin {
                match crate::ir::re_pattern_argument_hint(what) {
                    Some(hint) => self.report(hint.to_string()),
                    None => self.report(format!(
                        "an instance of {c} is used where {} is expected ({what})",
                        crate::compiler::operators::python_type_name(slot)
                    )),
                }
                return;
            }
        }
        // A builtin collection where an instance is expected would be read as
        // one, its fields being whatever the collection's block holds.
        if let IRType::Class(c) = slot {
            if matches!(
                value,
                IRType::List(_)
                    | IRType::Dict(..)
                    | IRType::Set(_)
                    | IRType::Tuple(_)
                    | IRType::VarTuple(_)
                    | IRType::Range
            ) {
                self.report(format!(
                    "{} is used where an instance of {c} is expected ({what})",
                    crate::compiler::operators::python_type_name(value)
                ));
                return;
            }
        }
        // A class where an instance is expected, or the other way round: one
        // would be read as the other.
        if let (IRType::ClassRef(c), IRType::Class(_)) | (IRType::Class(c), IRType::ClassRef(_)) =
            (value, slot)
        {
            let given = if matches!(value, IRType::ClassRef(_)) {
                format!("the class {c} itself")
            } else {
                format!("an instance of {c}")
            };
            self.report(format!(
                "{given} is used where {} is expected ({what})",
                match slot {
                    IRType::Class(s) => format!("an instance of {s}"),
                    _ => crate::type_to_string(slot),
                }
            ));
            return;
        }
        if let Some((v, s)) = element_mismatch(value, slot) {
            self.report(format!(
                "a {} is used where a {} is expected ({what}): its elements are read back as \
                 '{}' and they are '{}'. Hint: give both the same element type",
                crate::type_to_string(value),
                crate::type_to_string(slot),
                crate::type_to_string(&s),
                crate::type_to_string(&v)
            ));
            return;
        }
        let Some((v, s)) = self.class_mismatch(value, slot) else {
            return;
        };
        let hint = match self.common_base(&v, &s) {
            Some(base) => {
                format!("declare it with a class both inherit from, for example '{base}'")
            }
            None => "give the classes a common base class and declare it with that".to_string(),
        };
        self.report(format!(
            "a {v} is used where a {s} is expected ({what}). {v} is not a subclass of {s}, \
             so a method called on it would run {s}'s method. Hint: {hint}"
        ));
    }

    /// Refuse storing `value` into a slot with no type: an unannotated parameter
    /// or return value, or an element of a bare `list` / `dict` / `set`.
    ///
    /// Such a slot is one word, read back as an int, so only a value that is a
    /// word with no other state survives it: an int, a bool, None, or a
    /// function. A string lost its length, a float its width, and a
    /// collection or instance the type its reads need, so `len(s)` of a string
    /// passed to `def f(s)` answered its first four bytes, and strings from a
    /// `-> list` function stopped matching as dict keys (#116).
    pub fn check_untyped_store(&self, value: &IRType, slot: &IRType, what: &str) {
        fn lost(value: &IRType, slot: &IRType) -> Option<IRType> {
            // A function value is a word too, but one called through an
            // untyped place is called with word arguments for a word result,
            // so only a function whose signature is all words survives it.
            fn word(t: &IRType) -> bool {
                match t {
                    IRType::Int | IRType::Bool | IRType::None => true,
                    IRType::Callable {
                        params,
                        return_type,
                    } => params
                        .iter()
                        .chain(std::iter::once(return_type.as_ref()))
                        .all(|t| matches!(t, IRType::Unknown | IRType::Any) || word(t)),
                    _ => false,
                }
            }
            match (value, slot) {
                // An untyped parameter or return passes on another untyped
                // value, which is held to the same rule where it came from.
                (IRType::Unknown | IRType::Any, IRType::Unknown) => None,
                // The elements of a bare annotation take only values known to
                // be words: a list built by appends whose element type was
                // never learned may hold strings.
                (IRType::Any, IRType::Any) => None,
                (v, IRType::Unknown | IRType::Any) if !word(v) => Some(v.clone()),
                (IRType::List(v), IRType::List(s))
                | (IRType::Set(v), IRType::Set(s))
                | (IRType::VarTuple(v), IRType::VarTuple(s)) => lost(v, s),
                (IRType::Dict(vk, vv), IRType::Dict(sk, sv)) => {
                    lost(vk, sk).or_else(|| lost(vv, sv))
                }
                _ => None,
            }
        }
        if let Some(value_type) = lost(value, slot) {
            let shown = crate::compiler::operators::python_type_name(&value_type);
            let spelled = crate::type_to_string(&value_type);
            let hint = if matches!(slot, IRType::Unknown) {
                format!("annotate the parameter or return type, for example ': {spelled}'")
            } else {
                format!(
                    "annotate the collection's element type, for example 'List[{spelled}]' \
                     rather than a bare 'list'"
                )
            };
            self.report(format!(
                "a {shown} is passed through a place with no type ({what}), where it would be \
                 held as an int and read back wrong. Hint: {hint}"
            ));
        }
    }

    /// Class ids of `target` and every known subclass of it — the id set an
    /// instance tag may hold when the value `isinstance`-checks against
    /// `target`. Sorted for deterministic codegen.
    pub fn assignable_class_ids(&self, target: &str) -> Vec<i32> {
        let mut ids: Vec<i32> = self
            .class_map
            .values()
            .filter(|info| self.is_class_or_subclass(&info.name, target))
            .map(|info| info.class_id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Does a call to `method_name` on a receiver statically typed `class_name`
    /// have to dispatch through the vtable?
    ///
    /// Only when some class assignable to `class_name` resolves the name to a
    /// different implementation than `class_name` itself does. A method nothing
    /// overrides, a leaf class, and a call on a class with no subclasses all
    /// answer `None` and keep the direct call they have always had, so a
    /// program without overrides compiles to exactly what it did before.
    ///
    /// Returns the vtable column and the `call_indirect` type index.
    pub fn virtual_call(&self, class_name: &str, method_name: &str) -> Option<(u32, u32)> {
        let &(column, type_index) = self
            .virtual_slots
            .get(&format!("{class_name}::{method_name}"))?;
        let own = self.get_class_info(class_name)?.methods.get(method_name)?;
        let overridden = self
            .class_map
            .values()
            .filter(|info| self.is_class_or_subclass(&info.name, class_name))
            .any(|info| info.methods.get(method_name) != Some(own));
        overridden.then_some((column, type_index))
    }

    /// Where an instance says whether its field `name` was assigned, when a
    /// class variable of that name is read until it is
    /// (`module::shadowed_class_vars`).
    pub fn assigned_flag(&self, class: &str, name: &str) -> Option<u64> {
        let info = self.get_class_info(class)?;
        info.field_offsets
            .get(&format!("{ASSIGNED_FLAG}{name}"))
            .copied()
    }

    /// The classes an instance (or class object) of static type `class` may
    /// be, `class` first, then by id.
    pub fn classes_of(&self, class: &str) -> Vec<&ClassInfo> {
        let mut classes: Vec<&ClassInfo> = self
            .class_map
            .values()
            .filter(|c| self.is_class_or_subclass(&c.name, class))
            .collect();
        classes.sort_by_key(|c| (c.name != class, c.class_id));
        classes
    }

    /// The classes whose `method` a call on a `class` may reach.
    pub fn implementations(&self, class: &str, method: &str) -> Vec<String> {
        let mut owners: Vec<String> = Vec::new();
        for c in self.classes_of(class) {
            if let Some(owner) = c.method_owner.get(method) {
                if !owners.contains(owner) {
                    owners.push(owner.clone());
                }
            }
        }
        owners
    }

    /// Every implementation reachable through vtable column `column`: one per
    /// class row, so a caller can ask whether any of them can raise.
    pub fn virtual_implementations(&self, column: u32) -> impl Iterator<Item = u32> + '_ {
        let stride = self.vtable_stride;
        self.vtable_entries
            .iter()
            .skip(column as usize)
            .step_by(stride.max(1) as usize)
            .copied()
    }

    /// Record `n` frames expression codegen has just opened around nested
    /// emission; [`exit_expr_blocks`](Self::exit_expr_blocks) at their `end`.
    pub fn enter_expr_blocks(&self, n: u32) {
        self.expr_block_depth.set(self.expr_block_depth.get() + n);
    }

    pub fn exit_expr_blocks(&self, n: u32) {
        self.expr_block_depth.set(self.expr_block_depth.get() - n);
    }

    /// Take the next held slot, for a value that must survive nested emission.
    /// `None` past [`HELD_LOCALS`], which the caller reports. Every `Some` must
    /// be paired with [`release_held`](Self::release_held) once the nested
    /// emission is done; the slot's contents stay readable after release, until
    /// something takes it again.
    pub fn hold(&self) -> Option<u32> {
        let depth = self.held_depth.get();
        if depth >= HELD_LOCALS {
            return None;
        }
        self.held_depth.set(depth + 1);
        Some(self.held_local_base + depth)
    }

    /// Give back the slot the matching [`hold`](Self::hold) took.
    pub fn release_held(&self) {
        self.held_depth.set(self.held_depth.get() - 1);
    }

    /// [`hold`](Self::hold) for an f64. Pair with
    /// [`release_held_f64`](Self::release_held_f64).
    pub fn hold_f64(&self) -> Option<u32> {
        let depth = self.held_f64_depth.get();
        let slot = self.held_f64_locals.get(depth as usize).copied()?;
        self.held_f64_depth.set(depth + 1);
        Some(slot)
    }

    pub fn release_held_f64(&self) {
        self.held_f64_depth.set(self.held_f64_depth.get() - 1);
    }

    /// [`hold`](Self::hold) for an i64, reporting when the slots run out (the
    /// module still validates, with the error collected). Pair with
    /// [`release_held_i64`](Self::release_held_i64).
    pub fn hold_i64(&self) -> u32 {
        let depth = self.held_i64_depth.get();
        self.held_i64_depth.set(depth + 1);
        match self.held_i64_locals.get(depth as usize) {
            Some(slot) => *slot,
            None => {
                self.report(
                    "a set operation nests more deeply than the compiler reserves room for",
                );
                self.held_i64_locals.first().copied().unwrap_or(0)
            }
        }
    }

    pub fn release_held_i64(&self) {
        self.held_i64_depth.set(self.held_i64_depth.get() - 1);
    }

    /// The function index of the runtime helper `helper`, which the module
    /// will carry from now on.
    pub fn helper(&self, helper: crate::compiler::runtime::Helper) -> u32 {
        let mut helpers = self.helpers.borrow_mut();
        let position = match helpers.iter().position(|h| *h == helper) {
            Some(position) => position,
            None => {
                helpers.push(helper);
                helpers.len() - 1
            }
        };
        self.helper_base + position as u32
    }

    /// The function index of `__alloc`, for a call to it.
    pub fn alloc_fn(&self) -> u32 {
        self.alloc_used.set(true);
        self.alloc_func_index
    }

    /// The function index of `__alloc_obj`, for a call to it.
    pub fn alloc_obj_fn(&self) -> u32 {
        self.alloc_used.set(true);
        self.alloc_obj_func_index
    }

    /// The function index of `__i32_to_str`, for a call to it.
    pub fn i32_to_str_fn(&self) -> u32 {
        self.alloc_used.set(true);
        self.i32_to_str_func_index
    }

    /// The `__del__` each class with a finalizer resolves to: its class id,
    /// the function, and what the function returns. In class id order.
    pub fn finalizers(&self) -> Vec<(i32, u32, IRType)> {
        let mut found: Vec<(i32, u32, IRType)> = self
            .class_map
            .values()
            .filter_map(|info| {
                let function = *info.methods.get("__del__")?;
                let owner = info.method_owner.get("__del__")?;
                let result = self
                    .get_function_info(&format!("{owner}::__del__"))
                    .map(|f| f.return_type.clone())
                    .unwrap_or(IRType::None);
                Some((info.class_id, function, result))
            })
            .collect();
        found.sort_by_key(|(id, _, _)| *id);
        found
    }

    /// The class ids whose instances are finalized.
    pub fn finalizable_class_ids(&self) -> Vec<i32> {
        self.finalizers().into_iter().map(|(id, _, _)| id).collect()
    }

    /// The module globals that can hold a reference, in the order their
    /// definitions run: every one that is a word and not typed as a number.
    pub fn reference_globals(&self) -> Vec<u32> {
        let mut globals: Vec<u32> = self
            .module_global_index
            .iter()
            .filter(|(name, _)| {
                !matches!(
                    self.module_global_types.get(*name),
                    Some(IRType::Float | IRType::Int | IRType::Bool)
                )
            })
            .map(|(_, index)| *index)
            .collect();
        globals.sort_unstable();
        globals
    }

    /// Whether a value of this type can hold, or be, an object with a
    /// finalizer. An untyped place holds only numbers, None, and functions.
    pub fn reaches_finalizer(&self, ty: &IRType) -> bool {
        !self.finalizer_reach.is_empty() && type_reaches(ty, &self.finalizer_reach)
    }

    /// The classes a value typed as one can reach an object with a finalizer
    /// through: a class with a `__del__`, a base of one (a variable of the
    /// base may hold the subclass), and a class with a field of a type that
    /// reaches one. Empty when no class has a finalizer.
    pub fn classes_reaching_finalizers(&self) -> HashSet<String> {
        let mut reach: HashSet<String> = self
            .class_map
            .values()
            .filter(|info| info.methods.contains_key("__del__"))
            .map(|info| info.name.clone())
            .collect();
        if reach.is_empty() {
            return reach;
        }
        loop {
            let found: Vec<String> = self
                .class_map
                .values()
                .filter(|info| !reach.contains(&info.name))
                .filter(|info| {
                    reach
                        .iter()
                        .any(|sub| self.is_class_or_subclass(sub, &info.name))
                        || info.field_types.values().any(|t| type_reaches(t, &reach))
                })
                .map(|info| info.name.clone())
                .collect();
            if found.is_empty() {
                return reach;
            }
            reach.extend(found);
        }
    }

    /// Note that the statement being compiled stores to, or lets go of, a
    /// value of type `ty`: if that can be an object with a finalizer, the
    /// statement is followed by a check for one to run.
    pub fn note_drop(&self, ty: &IRType) {
        if self.reaches_finalizer(ty) {
            self.dropped_finalizable.set(true);
            self.function_drops.set(true);
        }
    }

    /// Add a local variable to the context
    pub fn add_local(&mut self, name: &str, var_type: IRType) -> u32 {
        let idx = self.local_count;
        self.locals_map.insert(
            name.to_string(),
            LocalInfo {
                index: idx,
                var_type,
            },
        );
        self.local_count += 1;
        idx
    }

    /// Get information about a local variable by name
    pub fn get_local_info(&self, name: &str) -> Option<&LocalInfo> {
        self.locals_map.get(name)
    }

    /// Get just the index of a local variable by name
    pub fn get_local_index(&self, name: &str) -> Option<u32> {
        self.locals_map.get(name).map(|info| info.index)
    }

    /// Add a function to the context
    pub fn add_function(
        &mut self,
        name: &str,
        index: u32,
        param_types: Vec<IRType>,
        return_type: IRType,
    ) {
        self.function_map.insert(
            name.to_string(),
            FunctionInfo {
                index,
                param_types,
                return_type,
            },
        );
    }

    /// Get information about a function by name
    pub fn get_function_info(&self, name: &str) -> Option<&FunctionInfo> {
        self.function_map.get(name)
    }

    /// Add a class to the context
    pub fn add_class(&mut self, class_info: ClassInfo) {
        self.class_map.insert(class_info.name.clone(), class_info);
    }

    /// Get information about a class by name
    pub fn get_class_info(&self, name: &str) -> Option<&ClassInfo> {
        self.class_map.get(name)
    }

    /// Register a module-level variable and its initializer.
    pub fn add_module_var(&mut self, name: &str, var_type: Option<IRType>, value: IRExpr) {
        self.module_vars.insert(name.to_string(), (var_type, value));
    }

    /// Look up a module-level variable's (declared type, initializer).
    pub fn get_module_var(&self, name: &str) -> Option<&(Option<IRType>, IRExpr)> {
        self.module_vars.get(name)
    }
}
