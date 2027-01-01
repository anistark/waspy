use crate::compiler::context::{
    comp_gen_local_name, comp_local_name, strlen_local_name, CompilationContext, LocalInfo,
    LoopContext, CALL_DEPTH_GLOBAL, COLLECTION_CAP, COLLECTION_DATA, COLLECTION_HEADER,
    COLLECTION_SLOT, DICT_ENTRY, EXC_TYPE_GLOBAL, HELD_F64_LOCALS, HELD_I64_LOCALS, HELD_LOCALS,
    SCRATCH_LOCALS,
};
use crate::compiler::emit::Function;
use crate::compiler::exceptions::EXC_VALUE_GLOBAL;
use crate::compiler::expression::emit_expr;
use crate::ir::{IRBody, IRConstant, IRExpr, IRFunction, IROp, IRStatement, IRType, MemoryLayout};
use wasm_encoder::{BlockType, Instruction, MemArg, ValType};

/// A function of the program whose body is compiled, waiting to be given
/// its prologue and exit. What those have to do depends on the whole module
/// (one that never allocates has no root stack to keep), so every body is
/// compiled first.
pub struct CompiledFunction {
    locals: Vec<(u32, ValType)>,
    result: ValType,
    frame: crate::compiler::emit::Frame,
    /// The locals the frame's offset and the end of its slots are kept in.
    frame_local: u32,
    temps_local: u32,
    /// Where on the root stack what the function owns starts: its
    /// arguments' temporaries when its caller handed them over, else its
    /// frame.
    args_local: u32,
    /// A spare word, and locals to hold the result (as a word, or a float)
    /// across the exit.
    spare_local: u32,
    result_local: u32,
    result_f64_local: u32,
    /// Whether the function's result can be a reference, which it then
    /// leaves on the root stack for its caller.
    returns_reference: bool,
    /// Whether a local of the function, or something it evaluates, can be
    /// the last reference to an object with a finalizer: its exit then
    /// checks for one to run, as its locals go.
    drops_finalizable: bool,
}

impl CompiledFunction {
    /// The finished function. `collects` says whether the module allocates
    /// at all.
    pub fn finish(self, ctx: &CompilationContext, collects: bool) -> Function {
        use crate::compiler::gc::{
            GcFn, ARGS_BASE_GLOBAL, COLLECT_DROPPED, FIN_LIVE_GLOBAL, NO_ARGS, RS_TOP_GLOBAL,
        };
        use crate::compiler::runtime::Helper;
        // In a module with finalizers every function takes over what its
        // caller pushed for its arguments, so that they go when it returns.
        let owns_args = collects && !ctx.finalizer_reach.is_empty();
        let check_exit = self.drops_finalizable && owns_args;
        let (spare_local, result_local, result_f64_local) =
            (self.spare_local, self.result_local, self.result_f64_local);
        let slot_bytes = (self.frame.slots * 4) as i32;
        let framed = collects && (self.frame.slots > 0 || self.frame.runtime_calls || owns_args);
        // What the exit pops the root stack back to.
        let base_local = if owns_args {
            self.args_local
        } else {
            self.frame_local
        };
        let enter = (framed && slot_bytes > 0).then(|| ctx.helper(Helper::Gc(GcFn::Enter)));
        let root = (collects && self.returns_reference).then(|| ctx.helper(Helper::Gc(GcFn::Root)));
        let (frame_local, temps_local) = (self.frame_local, self.temps_local);
        crate::compiler::emit::assemble(
            self.locals,
            self.result,
            &self.frame.body,
            |f| {
                if !framed {
                    return;
                }
                if owns_args {
                    f.instruction(&Instruction::GlobalGet(ARGS_BASE_GLOBAL));
                    f.instruction(&Instruction::LocalSet(base_local));
                    f.instruction(&Instruction::I32Const(NO_ARGS));
                    f.instruction(&Instruction::GlobalSet(ARGS_BASE_GLOBAL));
                    // No arguments were handed over: it owns from its frame.
                    f.instruction(&Instruction::LocalGet(base_local));
                    f.instruction(&Instruction::GlobalGet(RS_TOP_GLOBAL));
                    f.instruction(&Instruction::I32GtU);
                    f.instruction(&Instruction::If(BlockType::Empty));
                    f.instruction(&Instruction::GlobalGet(RS_TOP_GLOBAL));
                    f.instruction(&Instruction::LocalSet(base_local));
                    f.instruction(&Instruction::End);
                }
                match enter {
                    // A frame with slots is zeroed and may need room made.
                    Some(enter) => {
                        f.instruction(&Instruction::I32Const(slot_bytes));
                        f.instruction(&Instruction::Call(enter));
                        f.instruction(&Instruction::LocalTee(frame_local));
                        f.instruction(&Instruction::I32Const(slot_bytes));
                        f.instruction(&Instruction::I32Add);
                        f.instruction(&Instruction::LocalSet(temps_local));
                    }
                    // One without only marks where its temporaries start.
                    None => {
                        f.instruction(&Instruction::GlobalGet(RS_TOP_GLOBAL));
                        f.instruction(&Instruction::LocalTee(frame_local));
                        f.instruction(&Instruction::LocalSet(temps_local));
                    }
                }
            },
            |f| {
                if framed && check_exit {
                    // What this function owns is what it drops as it leaves, in
                    // the order CPython clears a frame: its arguments, then
                    // its locals. The result is kept.
                    let collect = ctx.helper(Helper::Gc(GcFn::Collect));
                    let float = self.result == ValType::F64;
                    f.instruction(&Instruction::LocalSet(if float {
                        result_f64_local
                    } else {
                        result_local
                    }));
                    f.instruction(&Instruction::GlobalGet(RS_TOP_GLOBAL));
                    f.instruction(&Instruction::LocalSet(spare_local));
                    f.instruction(&Instruction::LocalGet(base_local));
                    f.instruction(&Instruction::GlobalSet(RS_TOP_GLOBAL));
                    f.instruction(&Instruction::GlobalGet(FIN_LIVE_GLOBAL));
                    f.instruction(&Instruction::If(BlockType::Empty));
                    f.instruction(&Instruction::LocalGet(base_local));
                    f.instruction(&Instruction::LocalGet(spare_local));
                    f.instruction(&Instruction::I32Const(COLLECT_DROPPED));
                    if float {
                        f.instruction(&Instruction::I32Const(0));
                    } else {
                        f.instruction(&Instruction::LocalGet(result_local));
                    }
                    f.instruction(&Instruction::Call(collect));
                    f.instruction(&Instruction::End);
                    f.instruction(&Instruction::LocalGet(if float {
                        result_f64_local
                    } else {
                        result_local
                    }));
                } else if framed {
                    f.instruction(&Instruction::LocalGet(base_local));
                    f.instruction(&Instruction::GlobalSet(RS_TOP_GLOBAL));
                }
                // The result outlives the frame that held it: it is the
                // caller's temporary from here.
                if let Some(root) = root {
                    f.instruction(&Instruction::Call(root));
                }
            },
        )
    }
}

/// Compile an IR function's body
pub fn compile_function(
    ir_func: &IRFunction,
    ctx: &mut CompilationContext,
    memory_layout: &MemoryLayout,
    return_type: &IRType,
    owning_class: Option<&str>,
) -> CompiledFunction {
    ctx.locals_map.clear();
    ctx.loop_elements.clear();
    ctx.local_count = 0;
    // Errors reported from expression codegen are located by this name.
    ctx.current_function = Some(match owning_class {
        Some(class) => format!("{class}.{}", ir_func.name),
        None => display_function_name(&ir_func.name),
    });

    // An `__init__` method returns `self` (its first parameter) so the
    // instantiation site receives the freshly allocated instance pointer as
    // the constructor call's result. Python guarantees `__init__` returns
    // None, so no user return value competes with this.
    ctx.return_self = ir_func.name == "__init__"
        && matches!(ir_func.params.first(), Some(p) if matches!(p.param_type, IRType::Class(_)));

    // `super().method(...)` resolves the base class of the class whose method
    // body is being compiled.
    ctx.current_class = owning_class.map(str::to_string);
    ctx.current_return_type = return_type.clone();
    ctx.in_classmethod =
        owning_class.is_some() && ir_func.decorators.iter().any(|d| d == "classmethod");

    for (i, param) in ir_func.params.iter().enumerate() {
        let ty = match &param.param_type {
            // `cls` is a class, the one the method was called on.
            IRType::Class(class) if i == 0 && ctx.in_classmethod => IRType::ClassRef(class.clone()),
            ty => ty.clone(),
        };
        ctx.add_local(&param.name, ty);
    }
    // A string/bytes value is an (offset, length) pair everywhere else in
    // codegen, but a parameter arrives as the offset alone. Without a
    // companion, reading the parameter pushed one word where the rest of
    // codegen expects two, so narrowing it to a single word (as a dict key or a
    // collection element does) dropped the offset and kept whatever was
    // underneath. The companion is filled from the blob's own length prefix in
    // the prologue below. These are added only after every parameter has its
    // index: WASM parameters are locals 0..n-1, so a companion interleaved
    // among them would take the index the next parameter must have.
    for param in &ir_func.params {
        if matches!(param.param_type, IRType::String | IRType::Bytes) {
            ctx.add_local(&strlen_local_name(&param.name), IRType::Int);
        }
    }

    // A lifted function's environment cells hold what its creator stored.
    *ctx.cell_types.borrow_mut() = ctx
        .capture_types
        .get(&ir_func.name)
        .cloned()
        .unwrap_or_default();
    ctx.pending_captures.borrow_mut().clear();

    ctx.declared_globals = global_declarations(&ir_func.body).into_iter().collect();
    let mut declared: Vec<&String> = ctx.declared_globals.iter().collect();
    declared.sort();
    for name in declared {
        if !ctx.module_global_index.contains_key(name) {
            ctx.report(format!(
                "'global {name}' names no module-level definition. Hint: define '{name}' at \
                 module level"
            ));
        }
    }

    // Scan for variable declarations to allocate locals. The for-loop counter
    // is advanced during the scan and replayed during codegen, so reset it here.
    ctx.for_loop_seq = 0;
    ctx.scanning.set(true);
    scan_and_allocate_locals(&ir_func.body, ctx);
    ctx.scanning.set(false);

    // Reserve scratch locals after all params and named locals so temporary
    // calculations never clobber real variables. The i32 scratch run is absent
    // from locals_map (defaults to i32); the f64 scratch is registered so it is
    // declared as f64 and used for operand juggling during int/float coercion.
    ctx.temp_local = ctx.local_count;
    ctx.local_count += SCRATCH_LOCALS;
    // Held slots (see `HELD_LOCALS`): values that must survive the emission of
    // nested expressions, apart from the scratch run that emission uses.
    ctx.held_local_base = ctx.local_count;
    ctx.local_count += HELD_LOCALS;
    ctx.held_depth.set(0);
    ctx.temp_local_f64 = ctx.add_local("__f64_scratch", IRType::Float);
    ctx.temp_local_f64_2 = ctx.add_local("__f64_scratch2", IRType::Float);
    ctx.temp_local_f64_3 = ctx.add_local("__f64_scratch3", IRType::Float);
    ctx.held_f64_locals = (0..HELD_F64_LOCALS)
        .map(|i| ctx.add_local(&format!("__held_f64_{i}"), IRType::Float))
        .collect();
    ctx.held_f64_depth.set(0);
    ctx.i64_locals.clear();
    ctx.held_i64_locals = (0..HELD_I64_LOCALS)
        .map(|i| {
            let index = ctx.add_local(&format!("__held_i64_{i}"), IRType::Int);
            ctx.i64_locals.insert(index);
            index
        })
        .collect();
    ctx.held_i64_depth.set(0);
    // Held by an item assignment across its key and value emission. A statement
    // cannot nest inside its own sub-expressions, so one set per function does.
    ctx.assign_container_local = ctx.add_local("__assign_container", IRType::Int);
    ctx.assign_key_local = ctx.add_local("__assign_key", IRType::Int);
    ctx.assign_key_f64_local = ctx.add_local("__assign_key_f64", IRType::Float);
    // What the root stack is worked through (see `compiler::gc`).
    ctx.rs_frame_local = ctx.add_local("__rs_frame", IRType::Int);
    ctx.rs_temps_local = ctx.add_local("__rs_temps", IRType::Int);
    ctx.rs_spare_local = ctx.add_local("__rs_spare", IRType::Int);
    ctx.dropped_finalizable.set(false);
    ctx.touched_finalizable.set(false);
    ctx.function_drops.set(false);
    let args_local = ctx.add_local("__rs_args", IRType::Int);
    let result_local = ctx.add_local("__rs_result", IRType::Int);
    let result_f64_local = ctx.add_local("__rs_result_f64", IRType::Float);

    // Declare locals in index order, coalescing adjacent same-type runs. The
    // local index assigned by `add_local` must match the WASM declaration
    // order, so grouping all i32s then all f64s (which reorders indices) is
    // wrong once a function mixes int and float locals.
    let num_params = ir_func.params.len() as u32;
    let mut locals: Vec<(u32, ValType)> = Vec::new();
    for i in num_params..ctx.local_count {
        let val_type = match get_local_type_by_index(ctx, i) {
            _ if ctx.i64_locals.contains(&i) => ValType::I64,
            IRType::Float => ValType::F64,
            _ => ValType::I32,
        };
        match locals.last_mut() {
            Some((count, last)) if *last == val_type => *count += 1,
            _ => locals.push((1, val_type)),
        }
    }

    // The locals that can hold a reference: every parameter and named local
    // that is one word and is not typed as a number. A store to one is
    // mirrored in the function's frame on the root stack, where the collector
    // can see it. A local typed as a number is only ever read as one, so
    // whatever it holds is never followed.
    // A closure cell's local is declared an int by the pass that makes it,
    // and holds the cell's address.
    let eligible: std::collections::HashSet<u32> = ctx
        .locals_map
        .iter()
        .filter(|(name, info)| {
            info.index < ctx.temp_local
                && (name.starts_with("__cell_")
                    || !matches!(info.var_type, IRType::Int | IRType::Bool | IRType::Float))
        })
        .map(|(_, info)| info.index)
        .collect();
    let mut func = Function::user(
        eligible,
        ctx.rs_frame_local,
        ctx.alloc_func_index,
        ctx.returns_reference.clone(),
    );

    // Replay the same for-loop numbering used by the scan above so codegen
    // resolves the matching iterator helper locals.
    ctx.for_loop_seq = 0;

    // Loop-control bookkeeping starts empty for each function.
    ctx.block_depth = 0;
    ctx.loop_stack.clear();
    ctx.comp_depth.set(0);

    // Prologue: recover each string parameter's length from the four bytes
    // before its data, so the companion local reserved above is live before any
    // read of the parameter.
    for param in &ir_func.params {
        if !matches!(param.param_type, IRType::String | IRType::Bytes) {
            continue;
        }
        let (Some(off_idx), Some(len_idx)) = (
            ctx.get_local_index(&param.name),
            ctx.get_local_index(&strlen_local_name(&param.name)),
        ) else {
            continue;
        };
        func.instruction(&Instruction::LocalGet(off_idx));
        func.instruction(&Instruction::I32Const(crate::ir::STRING_LEN_PREFIX as i32));
        func.instruction(&Instruction::I32Sub);
        func.instruction(&Instruction::I32Load(MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        }));
        func.instruction(&Instruction::LocalSet(len_idx));
    }

    // A closure's environment is never null once made, so a null one is a
    // nested function called before its `def` ran, through a sibling that ran
    // first. CPython raises NameError there; trapping keeps it loud.
    if let Some(env) = ir_func
        .params
        .last()
        .filter(|p| p.name == "__env")
        .and_then(|p| ctx.get_local_index(&p.name))
    {
        func.instruction(&Instruction::LocalGet(env));
        func.instruction(&Instruction::I32Eqz);
        func.instruction(&Instruction::If(BlockType::Empty));
        func.instruction(&Instruction::Unreachable);
        func.instruction(&Instruction::End);
    }

    // Compile the function body
    compile_body(&ir_func.body, &mut func, ctx, memory_layout);

    // Every closure this function made reads its cells at the types they were
    // given here, now that every store is compiled.
    let pending = std::mem::take(&mut *ctx.pending_captures.borrow_mut());
    for (lambda, cells) in pending {
        let types: std::collections::HashMap<String, IRType> = cells
            .into_iter()
            .filter_map(|cell| {
                let ty = ctx.cell_types.borrow().get(&cell).cloned()?;
                Some((cell, ty))
            })
            .collect();
        ctx.capture_types.entry(lambda).or_default().extend(types);
    }

    // Add default return value if no explicit return. Use the resolved return
    // type (which may have been inferred from the body) so the fall-through
    // value matches the function's declared WASM result. `__init__` falls
    // through to `self` so instantiation receives the instance pointer.
    match return_type {
        IRType::Float => {
            func.instruction(&Instruction::F64Const(0.0_f64.into()));
        }
        _ if ctx.return_self => {
            func.instruction(&Instruction::LocalGet(0));
        }
        _ => {
            func.instruction(&Instruction::I32Const(0));
        }
    }

    // A local typed as a number when the function began and as a reference
    // now would have been left out of the frame.
    for (name, info) in &ctx.locals_map {
        let reference = !matches!(
            info.var_type,
            IRType::Int | IRType::Bool | IRType::Float | IRType::None | IRType::Unknown
        );
        if info.index < ctx.temp_local && reference && !func.is_eligible(info.index) {
            ctx.report(format!(
                "'{name}' is typed as a number where the function begins and as a {} later, \
                 so the collector would not see what it holds; this is a compiler bug",
                crate::type_to_string(&info.var_type)
            ));
        }
    }

    // Its arguments, its own locals, and whatever its statements let go of.
    let drops_finalizable = ctx.function_drops.get()
        || ctx
            .locals_map
            .values()
            .any(|info| info.index < ctx.temp_local && ctx.reaches_finalizer(&info.var_type));
    if drops_finalizable {
        func.note_root_use();
    }

    CompiledFunction {
        locals,
        result: if matches!(return_type, IRType::Float) {
            ValType::F64
        } else {
            ValType::I32
        },
        frame: func.into_frame(),
        frame_local: ctx.rs_frame_local,
        temps_local: ctx.rs_temps_local,
        args_local,
        spare_local: ctx.rs_spare_local,
        result_local,
        result_f64_local,
        drops_finalizable,
        // `__init__` answers the instance its caller made, and holds.
        returns_reference: !ctx.return_self
            && !matches!(
                return_type,
                IRType::Int | IRType::Bool | IRType::Float | IRType::None
            ),
    }
}

/// Whether `emitted` is `held` with some of its unknown members known: the
/// same collection shape, every member either equal or, where `held` does not
/// know it, any type. Only nested positions refine; a local's top-level width
/// is fixed before code generation.
fn refines(held: &IRType, emitted: &IRType) -> bool {
    fn member(held: &IRType, emitted: &IRType) -> bool {
        held == emitted || matches!(held, IRType::Unknown) || refines(held, emitted)
    }
    match (held, emitted) {
        (IRType::List(a), IRType::List(b))
        | (IRType::Set(a), IRType::Set(b))
        | (IRType::VarTuple(a), IRType::VarTuple(b)) => a != b && member(a, b),
        (IRType::Dict(ak, av), IRType::Dict(bk, bv)) => {
            (ak != bk || av != bv) && member(ak, bk) && member(av, bv)
        }
        (IRType::Tuple(a), IRType::Tuple(b)) => {
            a.len() == b.len() && a != b && a.iter().zip(b).all(|(a, b)| member(a, b))
        }
        _ => false,
    }
}

/// The method an in-place operator on a dict or set is: `d |= e` is
/// `d.update(e)`, `s &= t` is `s.intersection_update(t)`, and so on.
fn in_place_method(ty: &IRType, op: &IROp) -> Option<&'static str> {
    match (ty, op) {
        (IRType::Dict(_, _), IROp::BitOr) => Some("update"),
        (IRType::Set(_), IROp::BitOr) => Some("update"),
        (IRType::Set(_), IROp::BitAnd) => Some("intersection_update"),
        (IRType::Set(_), IROp::Sub) => Some("difference_update"),
        (IRType::Set(_), IROp::BitXor) => Some("symmetric_difference_update"),
        _ => None,
    }
}

/// The name an error inside a function reports: a lifted nested function as
/// its qualified Python name (`outer.inner`), a lifted lambda as `<lambda>`.
pub(crate) fn display_function_name(name: &str) -> String {
    let Some(rest) = name.strip_prefix("__lambda_") else {
        return name.to_string();
    };
    match rest.split_once('_') {
        Some((_, qualified)) => qualified.to_string(),
        None => "<lambda>".to_string(),
    }
}

/// The locals a handler at nesting `depth` keeps the caught exception's
/// class and object in, for a re-raise.
fn caught_code_local(depth: u32) -> String {
    format!("__exc_caught_{depth}")
}

fn caught_value_local(depth: u32) -> String {
    format!("__exc_caught_value_{depth}")
}

/// Record the pending exception as caught by a handler bound to `name` (if
/// any), binding the name to the exception object, and clear it: the handler
/// body may raise one of its own.
fn enter_handler(func: &mut Function, ctx: &mut CompilationContext, name: Option<&String>) {
    let depth = ctx.reraise_codes.len() as u32;
    let code_local = ctx
        .get_local_index(&caught_code_local(depth))
        .expect("the scan reserves a caught-code local per handler depth");
    let value_local = ctx
        .get_local_index(&caught_value_local(depth))
        .expect("the scan reserves a caught-value local per handler depth");
    func.instruction(&Instruction::GlobalGet(EXC_TYPE_GLOBAL));
    func.instruction(&Instruction::LocalSet(code_local));
    func.instruction(&Instruction::GlobalGet(EXC_VALUE_GLOBAL));
    func.instruction(&Instruction::LocalSet(value_local));
    if let Some(var_name) = name {
        if let Some(idx) = ctx.get_local_index(var_name) {
            func.instruction(&Instruction::LocalGet(value_local));
            func.instruction(&Instruction::LocalSet(idx));
        }
    }
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::GlobalSet(EXC_TYPE_GLOBAL));
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::GlobalSet(EXC_VALUE_GLOBAL));
    ctx.reraise_codes
        .push((name.cloned(), code_local, value_local));
}

/// A handler's end: the exception it caught is let go of, as CPython unbinds
/// the `as` name there. Only a program with finalizers can tell.
fn leave_handler(func: &mut Function, ctx: &mut CompilationContext, name: Option<&String>) {
    if ctx.finalizer_reach.is_empty() {
        return;
    }
    let Some((_, _, value_local)) = ctx.reraise_codes.last().cloned() else {
        return;
    };
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::LocalSet(value_local));
    if let Some(info) = name.and_then(|n| ctx.get_local_info(n)).cloned() {
        func.instruction(&Instruction::I32Const(0));
        func.instruction(&Instruction::LocalSet(info.index));
        ctx.note_drop(&info.var_type);
    }
}

/// The locals the next `finally` keeps the exception in flight in, numbered
/// with the loops so the scan and code generation agree.
fn finally_locals(ctx: &mut CompilationContext) -> (String, String) {
    let seq = ctx.for_loop_seq;
    ctx.for_loop_seq += 1;
    (format!("__fin_code_{seq}"), format!("__fin_value_{seq}"))
}

/// The local the next handler's `as` name lives in, numbered with the loops
/// so the scan and code generation agree.
fn handler_alias(ctx: &mut CompilationContext) -> String {
    let seq = ctx.for_loop_seq;
    ctx.for_loop_seq += 1;
    format!("__exc_as_{seq}")
}

/// Make `name` refer to the local `alias` until `unbind_alias`, returning
/// what it referred to before.
fn bind_alias(ctx: &mut CompilationContext, name: &str, alias: &str) -> Option<LocalInfo> {
    let info = ctx
        .locals_map
        .get(alias)
        .cloned()
        .expect("the alias is a local");
    ctx.locals_map.insert(name.to_string(), info)
}

fn unbind_alias(ctx: &mut CompilationContext, name: &str, saved: Option<LocalInfo>) {
    match saved {
        Some(info) => {
            ctx.locals_map.insert(name.to_string(), info);
        }
        None => {
            ctx.locals_map.remove(name);
        }
    }
}

/// The class a handler's `as` name holds: the one it names, or the nearest
/// common base of the several it names.
fn handler_class(ctx: &CompilationContext, types: &[String]) -> Option<String> {
    let mut known = types
        .iter()
        .filter(|t| crate::compiler::exceptions::is_exception_class(ctx, t));
    let first = known.next()?.clone();
    known.try_fold(first, |acc, t| ctx.common_base(&acc, t))
}

/// Push this function's default result value, the value a frame returns while
/// unwinding: nothing observes it, because every caller checks the pending
/// exception before using a result.
pub(crate) fn emit_default_result(func: &mut Function, ctx: &CompilationContext) {
    match ctx.current_return_type {
        IRType::Float => {
            func.instruction(&Instruction::F64Const(0.0_f64.into()));
        }
        // A function declared `-> None` still answers one word, the 0 its
        // callers drop. This pushed nothing, so a `-> None` function that
        // raised outside a `try` failed validation.
        _ => {
            func.instruction(&Instruction::I32Const(0));
        }
    }
}

/// Transfer control to wherever a pending exception has to go next.
///
/// Inside a `try`, that is the innermost enclosing `try` body's exception
/// block, whose end is the handler dispatch. Outside every `try`, the
/// exception leaves the function: the frame returns its default value and the
/// caller (which checked after the call) carries on unwinding. With no user
/// call below this frame the exception has escaped the program, so it traps
/// there rather than handing the host a value as if nothing had happened.
///
/// `extra_depth` is how many block frames the caller has opened since
/// `ctx.block_depth` was last updated (an `if` wrapping the check, typically),
/// so the branch target is counted from the right place.
pub(crate) fn emit_exception_transfer(
    func: &mut Function,
    ctx: &CompilationContext,
    extra_depth: u32,
) {
    if let Some(level) = ctx.try_stack.last().copied() {
        func.instruction(&Instruction::Br(
            ctx.block_depth + ctx.expr_block_depth.get() + extra_depth - level,
        ));
        return;
    }

    func.instruction(&Instruction::GlobalGet(CALL_DEPTH_GLOBAL));
    func.instruction(&Instruction::I32Eqz);
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::Unreachable);
    func.instruction(&Instruction::End);
    emit_default_result(func, ctx);
    func.instruction(&Instruction::Return);
}

/// Raise `name` from the point of the call: record the type and transfer
/// control, exactly as a `raise` statement does. `extra_depth` counts the block
/// frames the caller has opened since `ctx.block_depth` was last updated.
pub(crate) fn emit_raise(
    func: &mut Function,
    ctx: &CompilationContext,
    name: &str,
    arg: crate::compiler::exceptions::ExcArg,
    extra_depth: u32,
) {
    crate::compiler::exceptions::emit_raise_builtin(func, ctx, name, arg, extra_depth);
}

/// What a walk over a collection of `ty` binds: an element, a dict's key,
/// a str's characters.
pub(crate) fn walked_element(ty: &IRType) -> IRType {
    match ty {
        IRType::List(e) | IRType::VarTuple(e) | IRType::Set(e) => (**e).clone(),
        IRType::Dict(k, _) => (**k).clone(),
        IRType::String => IRType::String,
        IRType::Bytes | IRType::Range => IRType::Int,
        IRType::Tuple(members) => match members.first() {
            Some(first) if members.iter().all(|m| m == first) => first.clone(),
            _ => IRType::Unknown,
        },
        _ => IRType::Unknown,
    }
}

/// How a loop walks a collection, one step at a time as CPython's iterator
/// for it does.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Walk {
    /// A list or tuple, to wherever its end is at each step.
    Sequence,
    /// A deque's elements, held to the size it started at: CPython's
    /// iterator raises for any change to the deque.
    Deque,
    /// A dict's keys, held to the size it started at and to its keys. An
    /// `OrderedDict`'s (`ordered`) raise their own message, and only while
    /// a key is left: its iterator, having handed out the last, is done.
    Dict { float_key: bool, ordered: bool },
    /// A set's buckets, held to the size it started at.
    Set,
}

impl Walk {
    /// The walk over a value of `ty`, read from an instance of the
    /// `collections` class `kind` when there is one.
    pub(crate) fn of(ty: &IRType, kind: Option<crate::ir::collections::spec::Kind>) -> Walk {
        use crate::ir::collections::spec::Kind;
        match ty {
            IRType::Dict(key, _) => Walk::Dict {
                float_key: matches!(**key, IRType::Float),
                ordered: kind == Some(Kind::OrderedDict),
            },
            IRType::Set(_) => Walk::Set,
            IRType::List(_) if kind == Some(Kind::Deque) => Walk::Deque,
            _ => Walk::Sequence,
        }
    }

    /// The bytes between two of the walk's positions.
    pub(crate) fn stride(self) -> i32 {
        match self {
            Walk::Dict { .. } => DICT_ENTRY as i32,
            Walk::Set => crate::compiler::sets::SET_BUCKET as i32,
            Walk::Sequence | Walk::Deque => COLLECTION_SLOT as i32,
        }
    }
}

/// The `collections` class a walked value is an instance of, whose iterator
/// has rules of its own (`OrderedDict`, `deque`).
pub(crate) fn walk_kind(
    iterable: &IRExpr,
    ctx: &CompilationContext,
) -> Option<crate::ir::collections::spec::Kind> {
    // An instance walked through the data it reads as (`d.<data>()`).
    if let IRExpr::MethodCall {
        object,
        method_name,
        arguments,
    } = iterable
    {
        if method_name == crate::ir::DATA_METHOD && arguments.is_empty() {
            return walk_kind(object, ctx);
        }
    }
    match infer_value_type(iterable, ctx) {
        IRType::Class(class) => crate::ir::collections::spec::kind_of_class(&class),
        _ => None,
    }
}

/// The locals a `for` statement's walk keeps from one step to the next.
#[derive(Clone, Copy)]
pub(crate) struct WalkState {
    /// The collection.
    pub(crate) ptr: u32,
    /// The next position: an index, or a set's next bucket.
    pub(crate) at: u32,
    /// The size when the walk began.
    pub(crate) len: u32,
    /// The word of the key a dict walk bound last, and a float key's high
    /// word.
    pub(crate) key: u32,
    pub(crate) key_hi: u32,
}

/// Where the position a walk bound last is.
#[derive(Clone, Copy)]
pub(crate) enum LastAt {
    /// One before the next position this local holds (a `for` statement's
    /// counter), so -1 before the first step.
    BeforeNext(u32),
    /// In this local (a `__walk_next` call's argument).
    Is(u32),
}

/// How the key a dict walk bound last is held.
#[derive(Clone, Copy)]
pub(crate) enum KeyHeld {
    /// One word.
    Word(u32),
    /// A float key's two words.
    Halves(u32, u32),
    /// A float key, in an f64 local.
    Float(u32),
}

fn push_last(func: &mut Function, last: LastAt) {
    match last {
        LastAt::BeforeNext(next) => {
            func.instruction(&Instruction::LocalGet(next));
            func.instruction(&Instruction::I32Const(1));
            func.instruction(&Instruction::I32Sub);
        }
        LastAt::Is(local) => {
            func.instruction(&Instruction::LocalGet(local));
        }
    }
}

/// Raise the `RuntimeError` a walk over a changed collection raises. In a
/// function no caller looks for an exception from (the analysis saw nothing
/// in it that changes a collection: one was changed through a call), it
/// traps instead, which nothing could have caught either.
fn emit_walk_raise(func: &mut Function, ctx: &CompilationContext, message: &'static str) {
    if ctx.current_raises || !ctx.try_stack.is_empty() {
        emit_raise(
            func,
            ctx,
            "RuntimeError",
            crate::compiler::exceptions::ExcArg::Text(message),
            2,
        );
    } else {
        func.instruction(&Instruction::Unreachable);
    }
}

/// The check CPython's dict and set iterators make on every step after the
/// first: the collection is still the size the walk began at, and a dict's
/// key bound last is still at its position. A dict's keys can change without
/// its size changing (a key renamed with `d[new] = d.pop(old)`), and where
/// CPython walks on, finishes, or raises then depends on how its table is
/// laid out, so that raises its error at once.
pub(crate) fn emit_walk_check(
    func: &mut Function,
    ctx: &CompilationContext,
    walk: Walk,
    ptr: u32,
    len: u32,
    last: LastAt,
    key: KeyHeld,
) {
    const ORDERED: &str = "OrderedDict mutated during iteration";
    let (size_message, keys_message) = match walk {
        Walk::Sequence => return,
        Walk::Deque => ("deque mutated during iteration", None),
        Walk::Dict { ordered: true, .. } => (ORDERED, Some(ORDERED)),
        Walk::Dict { .. } => (
            "dictionary changed size during iteration",
            Some("dictionary keys changed during iteration"),
        ),
        Walk::Set => ("Set changed size during iteration", None),
    };
    let word = |offset: u32| MemArg {
        offset: offset as u64,
        align: 2,
        memory_index: 0,
    };
    push_last(func, last);
    func.instruction(&Instruction::I32Const(0));
    func.instruction(&Instruction::I32GeS);
    if let Walk::Dict { ordered: true, .. } = walk {
        // Not after the last key: the walk is over then, whatever changed.
        push_last(func, last);
        func.instruction(&Instruction::LocalGet(len));
        func.instruction(&Instruction::I32Const(1));
        func.instruction(&Instruction::I32Sub);
        func.instruction(&Instruction::I32Ne);
        func.instruction(&Instruction::I32And);
    }
    func.instruction(&Instruction::If(BlockType::Empty));
    func.instruction(&Instruction::LocalGet(ptr));
    func.instruction(&Instruction::I32Load(word(0)));
    func.instruction(&Instruction::LocalGet(len));
    func.instruction(&Instruction::I32Ne);
    func.instruction(&Instruction::If(BlockType::Empty));
    emit_walk_raise(func, ctx, size_message);
    func.instruction(&Instruction::End);
    if let Some(keys_message) = keys_message {
        // The slot of the key bound last: the size is unchanged, so the
        // position is still inside the dict.
        let slot = ctx.temp_local;
        func.instruction(&Instruction::LocalGet(ptr));
        func.instruction(&Instruction::I32Load(word(COLLECTION_DATA)));
        push_last(func, last);
        func.instruction(&Instruction::I32Const(DICT_ENTRY as i32));
        func.instruction(&Instruction::I32Mul);
        func.instruction(&Instruction::I32Add);
        func.instruction(&Instruction::LocalSet(slot));
        match key {
            KeyHeld::Word(k) => {
                func.instruction(&Instruction::LocalGet(slot));
                func.instruction(&Instruction::I32Load(word(0)));
                func.instruction(&Instruction::LocalGet(k));
                func.instruction(&Instruction::I32Ne);
            }
            KeyHeld::Halves(lo, hi) => {
                func.instruction(&Instruction::LocalGet(slot));
                func.instruction(&Instruction::I32Load(word(0)));
                func.instruction(&Instruction::LocalGet(lo));
                func.instruction(&Instruction::I32Ne);
                func.instruction(&Instruction::LocalGet(slot));
                func.instruction(&Instruction::I32Load(word(4)));
                func.instruction(&Instruction::LocalGet(hi));
                func.instruction(&Instruction::I32Ne);
                func.instruction(&Instruction::I32Or);
            }
            KeyHeld::Float(f) => {
                func.instruction(&Instruction::LocalGet(slot));
                func.instruction(&Instruction::I64Load(MemArg {
                    offset: 0,
                    align: 3,
                    memory_index: 0,
                }));
                func.instruction(&Instruction::LocalGet(f));
                func.instruction(&Instruction::I64ReinterpretF64);
                func.instruction(&Instruction::I64Ne);
            }
        }
        func.instruction(&Instruction::If(BlockType::Empty));
        emit_walk_raise(func, ctx, keys_message);
        func.instruction(&Instruction::End);
    }
    func.instruction(&Instruction::End);
}

/// Move a set walk's position (`at`, a bucket) on to the next live bucket
/// at or after it, through the set's current table, which a resize
/// replaces. It is left at the table's size past the last.
pub(crate) fn emit_set_seek_live(func: &mut Function, set: u32, at: u32) {
    use crate::compiler::sets::{SET_BUCKET, SET_CAP, SET_DATA, SET_LIVE};
    let word = |offset: u32| MemArg {
        offset: offset as u64,
        align: 2,
        memory_index: 0,
    };
    func.instruction(&Instruction::Block(BlockType::Empty));
    func.instruction(&Instruction::Loop(BlockType::Empty));
    func.instruction(&Instruction::LocalGet(at));
    func.instruction(&Instruction::LocalGet(set));
    func.instruction(&Instruction::I32Load(word(SET_CAP)));
    func.instruction(&Instruction::I32GeS);
    func.instruction(&Instruction::BrIf(1));
    func.instruction(&Instruction::LocalGet(set));
    func.instruction(&Instruction::I32Load(word(SET_DATA)));
    func.instruction(&Instruction::LocalGet(at));
    func.instruction(&Instruction::I32Const(SET_BUCKET as i32));
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::I32Load(word(0)));
    func.instruction(&Instruction::I32Const(SET_LIVE));
    func.instruction(&Instruction::I32Eq);
    func.instruction(&Instruction::BrIf(1));
    func.instruction(&Instruction::LocalGet(at));
    func.instruction(&Instruction::I32Const(1));
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::LocalSet(at));
    func.instruction(&Instruction::Br(0));
    func.instruction(&Instruction::End);
    func.instruction(&Instruction::End);
}

/// Push whether a `for` statement's walk is past its end (a set's position
/// first moved on to its next live bucket).
pub(crate) fn emit_walk_past_end(func: &mut Function, walk: Walk, s: WalkState) {
    let word = |offset: u32| MemArg {
        offset: offset as u64,
        align: 2,
        memory_index: 0,
    };
    func.instruction(&Instruction::LocalGet(s.at));
    match walk {
        Walk::Sequence => {
            func.instruction(&Instruction::LocalGet(s.ptr));
            func.instruction(&Instruction::I32Load(word(0)));
        }
        Walk::Dict { .. } | Walk::Deque => {
            func.instruction(&Instruction::LocalGet(s.len));
        }
        Walk::Set => {
            func.instruction(&Instruction::Drop);
            emit_set_seek_live(func, s.ptr, s.at);
            func.instruction(&Instruction::LocalGet(s.at));
            func.instruction(&Instruction::LocalGet(s.ptr));
            func.instruction(&Instruction::I32Load(word(crate::compiler::sets::SET_CAP)));
        }
    }
    func.instruction(&Instruction::I32GeS);
}

/// Push the address of the element at a `for` statement's position: a
/// list's slot, a dict's key slot, a set's bucket value.
pub(crate) fn emit_walk_slot(func: &mut Function, walk: Walk, s: WalkState, stride: i32) {
    let (data, value) = match walk {
        Walk::Set => (
            crate::compiler::sets::SET_DATA,
            crate::compiler::sets::SET_BUCKET_VALUE,
        ),
        _ => (COLLECTION_DATA, 0),
    };
    func.instruction(&Instruction::LocalGet(s.ptr));
    func.instruction(&Instruction::I32Load(MemArg {
        offset: data as u64,
        align: 2,
        memory_index: 0,
    }));
    func.instruction(&Instruction::LocalGet(s.at));
    func.instruction(&Instruction::I32Const(stride));
    func.instruction(&Instruction::I32Mul);
    func.instruction(&Instruction::I32Add);
    if value > 0 {
        func.instruction(&Instruction::I32Const(value as i32));
        func.instruction(&Instruction::I32Add);
    }
}

/// With a dict key's slot address on the stack, keep the key it holds for
/// the next step's check, and leave the address.
pub(crate) fn emit_walk_keep_key(
    func: &mut Function,
    ctx: &CompilationContext,
    s: WalkState,
    float_key: bool,
) {
    let slot = ctx.temp_local;
    let word = |offset: u64| MemArg {
        offset,
        align: 2,
        memory_index: 0,
    };
    func.instruction(&Instruction::LocalSet(slot));
    func.instruction(&Instruction::LocalGet(slot));
    func.instruction(&Instruction::I32Load(word(0)));
    func.instruction(&Instruction::LocalSet(s.key));
    if float_key {
        func.instruction(&Instruction::LocalGet(slot));
        func.instruction(&Instruction::I32Load(word(4)));
        func.instruction(&Instruction::LocalSet(s.key_hi));
    }
    func.instruction(&Instruction::LocalGet(slot));
}

/// The check emitted after a call that can raise: if the callee left an
/// exception pending, keep unwinding instead of using its result.
pub(crate) fn emit_post_call_check(func: &mut Function, ctx: &CompilationContext) {
    func.instruction(&Instruction::GlobalGet(EXC_TYPE_GLOBAL));
    func.instruction(&Instruction::If(BlockType::Empty));
    // The `if` frame itself is one level deeper than the recorded block depth.
    emit_exception_transfer(func, ctx, 1);
    func.instruction(&Instruction::End);
}

/// Maintain the call-depth counter around a call that can raise. `delta` is +1
/// before the call and -1 after it.
pub(crate) fn emit_call_depth_step(func: &mut Function, delta: i32) {
    func.instruction(&Instruction::GlobalGet(CALL_DEPTH_GLOBAL));
    func.instruction(&Instruction::I32Const(delta));
    func.instruction(&Instruction::I32Add);
    func.instruction(&Instruction::GlobalSet(CALL_DEPTH_GLOBAL));
}

/// Call the property setter of the instance's own class, the instance and the
/// value on the stack: `setters` by class id, and `own` for any other. A class
/// that states the property again without a setter has none, CPython's
/// `AttributeError`, which traps here.
fn emit_overridden_setter(
    func: &mut Function,
    ctx: &CompilationContext,
    attribute: &str,
    own: (u32, Option<&IRType>),
    instance: u32,
    setters: &[(i32, Option<u32>)],
) {
    let float = matches!(own.1, Some(IRType::Float));
    let signature = |index: u32| {
        ctx.function_map
            .values()
            .find(|f| f.index == index)
            .map(|f| f.param_types.clone())
    };
    let wide =
        |types: Option<Vec<IRType>>| types.is_some_and(|t| matches!(t.get(1), Some(IRType::Float)));
    let alike = |index: u32| {
        signature(index).map(|t| t.get(1).cloned()) == signature(own.0).map(|t| t.get(1).cloned())
    };
    if setters
        .iter()
        .any(|(_, s)| s.is_some_and(|s| wide(signature(s)) != float || !alike(s)))
    {
        ctx.report(format!(
            "the setter of '{attribute}' is overridden with a value of another type, so an \
             assignment through the base class cannot reach both. Hint: declare the same type"
        ));
    }
    let value = if float {
        match ctx.hold_f64() {
            Some(slot) => slot,
            None => {
                ctx.report(format!(
                    "the assignment to '{attribute}' is nested too deep. Hint: assign the value \
                     to a variable first"
                ));
                return;
            }
        }
    } else {
        crate::compiler::equality::hold(ctx)
    };
    func.instruction(&Instruction::LocalSet(value));
    func.instruction(&Instruction::Drop);
    let call = |func: &mut Function, index: Option<u32>| match index {
        Some(index) => {
            func.instruction(&Instruction::LocalGet(instance));
            func.instruction(&Instruction::LocalGet(value));
            crate::compiler::expression::emit_user_call(func, ctx, index);
        }
        None => {
            func.instruction(&Instruction::Unreachable);
            func.instruction(&Instruction::I32Const(0));
        }
    };
    for (id, index) in setters {
        func.instruction(&Instruction::LocalGet(instance));
        func.instruction(&Instruction::I32Load(MemArg {
            offset: 0,
            align: 2,
            memory_index: 0,
        }));
        func.instruction(&Instruction::I32Const(*id));
        func.instruction(&Instruction::I32Eq);
        func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
        ctx.enter_expr_blocks(1);
        call(func, *index);
        func.instruction(&Instruction::Else);
    }
    call(func, Some(own.0));
    for _ in setters {
        func.instruction(&Instruction::End);
    }
    ctx.exit_expr_blocks(setters.len() as u32);
    if float {
        ctx.release_held_f64();
    } else {
        ctx.release_held();
    }
}

/// The static type of a plain path (a name, or attributes off one) without
/// emitting any code for it: a local's type, then each field's type in turn.
fn static_path_type(expr: &IRExpr, ctx: &CompilationContext) -> Option<IRType> {
    match expr {
        IRExpr::Variable(name) | IRExpr::Param(name) => {
            ctx.get_local_info(name).map(|info| info.var_type.clone())
        }
        IRExpr::CellLoad { cell } => ctx.cell_types.borrow().get(cell).cloned(),
        IRExpr::Attribute { object, attribute } => match static_path_type(object, ctx)? {
            IRType::Class(class_name) => lookup_field(ctx, &class_name, attribute).map(|(_, t)| t),
            _ => None,
        },
        _ => None,
    }
}

/// Resolve a class field to its `(byte offset, value type)`, if known.
pub(crate) fn lookup_field(
    ctx: &CompilationContext,
    class_name: &str,
    field: &str,
) -> Option<(u64, IRType)> {
    let class_info = ctx.get_class_info(class_name)?;
    let offset = *class_info.field_offsets.get(field)?;
    let ty = class_info
        .field_types
        .get(field)
        .cloned()
        .unwrap_or(IRType::Unknown);
    Some((offset, ty))
}

/// What reading `attribute` of an instance of `class` answers when it is a
/// `@property`: its getter's declared result.
pub(crate) fn property_type(
    ctx: &CompilationContext,
    class: &str,
    attribute: &str,
) -> Option<IRType> {
    let ci = ctx.get_class_info(class)?;
    if !matches!(
        ci.method_kinds.get(attribute),
        Some(crate::ir::MethodKind::PropertyGetter)
    ) {
        return None;
    }
    let owner = ci
        .method_owner
        .get(attribute)
        .cloned()
        .unwrap_or_else(|| class.to_string());
    ctx.get_function_info(&format!("{owner}::{attribute}"))
        .map(|f| f.return_type.clone())
}

/// Store instruction for a field of the given type (f64 for floats, i32 else).
fn store_field_instr(ty: &IRType, offset: u64) -> Instruction<'static> {
    let mem = MemArg {
        offset,
        align: if matches!(ty, IRType::Float) { 3 } else { 2 },
        memory_index: 0,
    };
    if matches!(ty, IRType::Float) {
        Instruction::F64Store(mem)
    } else {
        Instruction::I32Store(mem)
    }
}

/// Load instruction for a field of the given type (f64 for floats, i32 else).
pub(crate) fn load_field_instr(ty: &IRType, offset: u64) -> Instruction<'static> {
    let mem = MemArg {
        offset,
        align: if matches!(ty, IRType::Float) { 3 } else { 2 },
        memory_index: 0,
    };
    if matches!(ty, IRType::Float) {
        Instruction::F64Load(mem)
    } else {
        Instruction::I32Load(mem)
    }
}

/// Get the type of a local variable by its index
fn get_local_type_by_index(ctx: &CompilationContext, index: u32) -> IRType {
    for local_info in ctx.locals_map.values() {
        if local_info.index == index {
            return local_info.var_type.clone();
        }
    }
    IRType::Int // Default to i32
}

/// Reserve a named local if it has not been allocated yet. Used by the scan to
/// pre-declare the compiler's internal helper locals (exception state, context
/// managers, ...) so codegen never adds locals after the function's local
/// vector is fixed.
fn ensure_local(ctx: &mut CompilationContext, name: &str, var_type: IRType) {
    if ctx.get_local_index(name).is_none() {
        ctx.add_local(name, var_type);
    }
}

/// Best-effort type inference for an unannotated assignment value. Used to
/// decide a local's WASM value type (f64 vs i32) and to recognise string/bytes
/// locals so a companion length local can be reserved for them. It only needs
/// to recognise float- and string/bytes-producing expressions confidently;
/// anything else is left `Unknown` (an i32 slot, which collections and pointers
/// also use).
pub(crate) fn infer_value_type(value: &IRExpr, ctx: &CompilationContext) -> IRType {
    // A call of a standard-library template answers what its instance for
    // the arguments' types does (`ir::pystdlib`).
    if let Some(ty) = crate::compiler::expression::template_call_type(value, ctx) {
        return ty;
    }
    // An operator on an instance answers what its special method does. A
    // binary operator is one only when an operand is an instance, which its
    // arm below checks first: asking the rewrite of every operator in a chain
    // would type each operand twice per level.
    if !matches!(value, IRExpr::BinaryOp { .. }) {
        if let Some(call) = crate::compiler::dunders::rewrite(value, ctx) {
            return infer_value_type(&call, ctx);
        }
    }
    // A JavaScript operation answers what the bridge's intrinsic does.
    if let IRExpr::FunctionCall { function_name, .. } = value {
        if !ctx.js.is_empty() && ctx.get_function_info(function_name).is_none() {
            if let Some(ty) = crate::compiler::js::intrinsic_type(function_name) {
                return ty;
            }
        }
    }
    // A call into the standard library answers the type its function does.
    if let Some(ty) = crate::compiler::stdlib::result_type(value, ctx) {
        return ty;
    }
    match value {
        IRExpr::Const(IRConstant::Float(_)) => IRType::Float,
        IRExpr::Const(IRConstant::String(_)) => IRType::String,
        IRExpr::Const(IRConstant::Bytes(_)) => IRType::Bytes,
        IRExpr::BinaryOp { left, right, op } => {
            let lt = infer_value_type(left, ctx);
            let rt = infer_value_type(right, ctx);
            if matches!(lt, IRType::Class(_)) || matches!(rt, IRType::Class(_)) {
                if let Some(call) = crate::compiler::dunders::rewrite(value, ctx) {
                    return infer_value_type(&call, ctx);
                }
            }
            // An int to a negative constant power is a float, as `/` is.
            if lt == IRType::Float
                || rt == IRType::Float
                || matches!(op, IROp::Div)
                || (matches!(op, IROp::Pow) && crate::ir::infer::is_negative_int_constant(right))
            {
                IRType::Float
            } else if matches!(op, IROp::Add | IROp::Mul)
                && matches!(lt, IRType::String | IRType::Bytes)
            {
                // Concatenation and repetition yield the same kind.
                lt
            } else if matches!(op, IROp::Add) && matches!(lt, IRType::List(_)) && lt == rt {
                // Two lists of one element type join into another.
                lt
            } else if matches!(op, IROp::Mul) && matches!(rt, IRType::String | IRType::Bytes) {
                rt
            } else if matches!(op, IROp::Mul)
                && matches!(lt, IRType::List(_))
                && matches!(rt, IRType::Int | IRType::Bool | IRType::Unknown)
            {
                // Repetition of a list is a list of its elements.
                lt
            } else if matches!(op, IROp::Mul)
                && matches!(rt, IRType::List(_))
                && matches!(lt, IRType::Int | IRType::Bool | IRType::Unknown)
            {
                rt
            } else {
                IRType::Unknown
            }
        }
        IRExpr::UnaryOp { operand, .. } => infer_value_type(operand, ctx),
        // `d.get(key)` of a dict of numbers is an optional number.
        IRExpr::MethodCall {
            method_name,
            arguments,
            ..
        } if method_name == "get" && arguments.len() == 1 => {
            crate::compiler::expression::quick_type(value, ctx).unwrap_or(IRType::Unknown)
        }
        // A class named as a value is its class object.
        IRExpr::Variable(name)
            if !ctx.locals_map.contains_key(name)
                && !ctx.module_global_index.contains_key(name)
                && ctx.get_class_info(name).is_some() =>
        {
            IRType::ClassRef(name.clone())
        }
        IRExpr::BoolOp { left, right, op } => crate::compiler::expression::bool_op_type(
            infer_value_type(left, ctx),
            infer_value_type(right, ctx),
            op,
        ),
        IRExpr::Conditional { body, orelse, .. } => {
            match (infer_value_type(body, ctx), infer_value_type(orelse, ctx)) {
                (a, b) if a == b => a,
                // An int arm the inference cannot see would be widened.
                (IRType::Unknown, t) | (t, IRType::Unknown) if t != IRType::Float => t,
                _ => IRType::Unknown,
            }
        }
        // A tuple carries one type per position. `for k, v in pairs` needs
        // these so a string member binds as a string rather than a bare word.
        IRExpr::TupleLiteral(items) => {
            IRType::Tuple(items.iter().map(|e| literal_member_type(e, ctx)).collect())
        }
        // Float-valued stdlib constants (e.g. `math.pi`, `math.e`) must make
        // their local an f64; otherwise the f64 store lands in an i32 slot.
        IRExpr::Attribute { object, attribute } => match object.as_ref() {
            IRExpr::Variable(module)
                if matches!(
                    crate::stdlib::get_stdlib_attributes(module, attribute),
                    Some(crate::stdlib::StdlibValue::Float(_))
                ) =>
            {
                IRType::Float
            }
            // An instance's field, as the class layout typed it (through an
            // optional one too, which is checked for None where it is read).
            _ => crate::compiler::expression::quick_type(value, ctx).unwrap_or_else(|| {
                match infer_value_type(object, ctx) {
                    IRType::Optional(inner) => match *inner {
                        IRType::Class(class) => lookup_field(ctx, &class, attribute)
                            .map(|(_, t)| t)
                            .unwrap_or(IRType::Unknown),
                        _ => IRType::Unknown,
                    },
                    IRType::Class(class) => lookup_field(ctx, &class, attribute)
                        .map(|(_, t)| t)
                        .or_else(|| property_type(ctx, &class, attribute))
                        .unwrap_or(IRType::Unknown),
                    // A class variable read through its class.
                    IRType::ClassRef(class) => {
                        crate::compiler::expression::class_var_global(ctx, &class, attribute)
                            .and_then(|g| ctx.module_global_types.get(&g).cloned())
                            .unwrap_or(IRType::Unknown)
                    }
                    _ => IRType::Unknown,
                }
            }),
        },
        // A `next()` answers what its pull does.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == crate::ir::NEXT_FN => arguments
            .first()
            .map_or(IRType::Unknown, |pull| infer_value_type(pull, ctx)),
        // An optional instance, checked for None, is the instance.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == crate::ir::SOME_FN => {
            match arguments.first().map(|a| infer_value_type(a, ctx)) {
                Some(IRType::Optional(inner)) => *inner,
                Some(other) => other,
                None => IRType::Unknown,
            }
        }
        // Slicing a string/bytes yields the same kind; indexing a string yields
        // a one-character string (bytes/list indexing yields a scalar).
        // A slice is the kind of sequence it was taken from.
        IRExpr::Slicing { container, .. } => match infer_value_type(container, ctx) {
            t @ (IRType::String | IRType::Bytes | IRType::List(_) | IRType::VarTuple(_)) => t,
            _ => IRType::Unknown,
        },
        IRExpr::Indexing { container, index } => match infer_value_type(container, ctx) {
            IRType::String => IRType::String,
            // A member of a tuple at a constant position, an element of a
            // sequence, a dict's value.
            IRType::Tuple(members) => match index.as_ref() {
                IRExpr::Const(IRConstant::Int(i)) => {
                    let i = if *i < 0 { members.len() as i32 + i } else { *i };
                    members.get(i as usize).cloned().unwrap_or(IRType::Unknown)
                }
                _ => IRType::Unknown,
            },
            IRType::List(e) | IRType::VarTuple(e) => *e,
            IRType::Dict(_, v) => *v,
            _ => IRType::Unknown,
        },
        // A local, else a module global.
        IRExpr::Variable(name) | IRExpr::Param(name) => ctx
            .get_local_info(name)
            .map(|info| info.var_type.clone())
            .or_else(|| ctx.module_global_types.get(name).cloned())
            .unwrap_or(IRType::Unknown),
        // A comprehension's element type isn't resolved until codegen, but the
        // result is always a pointer-shaped collection (an i32 slot), which is
        // what the local's WASM type needs to know.
        // Once the scan has typed the targets (they are renamed apart, so
        // the names are this comprehension's), the element's type is known
        // where it is plain.
        IRExpr::Comprehension {
            kind,
            element,
            value,
            ..
        } => {
            // A nested comprehension's lists (`[[f(x) for x in r] for r in m]`)
            // are typed too, so what walks them knows their elements.
            let plain = |e: &IRExpr| match infer_value_type(e, ctx) {
                t @ (IRType::Class(_)
                | IRType::Tuple(_)
                | IRType::String
                | IRType::Float
                | IRType::List(_)
                | IRType::Set(_)
                | IRType::Dict(..)) => t,
                _ => IRType::Unknown,
            };
            match kind {
                crate::ir::IRComprehensionKind::List => IRType::List(Box::new(plain(element))),
                crate::ir::IRComprehensionKind::Set => IRType::Set(Box::new(plain(element))),
                crate::ir::IRComprehensionKind::Dict => IRType::Dict(
                    Box::new(plain(element)),
                    Box::new(value.as_deref().map(plain).unwrap_or(IRType::Unknown)),
                ),
            }
        }
        // A collection literal's element type decides how its elements are
        // loaded back out (`for x in xs` over a float list must bind an f64
        // loop variable), so keep the element type instead of collapsing the
        // literal to a bare pointer.
        IRExpr::ListLiteral(elems) => IRType::List(Box::new(literal_elem_type(elems, ctx))),
        IRExpr::SetLiteral(elems) => IRType::Set(Box::new(literal_elem_type(elems, ctx))),
        // A dict of scalars or strings, whose loop targets need the width
        // (an f64 local) or the length companion a string needs. Anything
        // richer is left for the emitted value to type.
        IRExpr::DictLiteral(entries) if !entries.is_empty() => {
            let (keys, values): (Vec<IRExpr>, Vec<IRExpr>) = entries.iter().cloned().unzip();
            let scalar = |t: &IRType| {
                matches!(
                    t,
                    IRType::Int | IRType::Float | IRType::Bool | IRType::String
                )
            };
            // An int or bool literal is its type here, though elsewhere the
            // inference leaves it to code generation.
            let of = |items: &[IRExpr]| {
                let mut types = items.iter().map(|e| match e {
                    IRExpr::Const(IRConstant::Int(_)) => IRType::Int,
                    IRExpr::Const(IRConstant::Bool(_)) => IRType::Bool,
                    other => infer_value_type(other, ctx),
                });
                let first = types.next().unwrap_or(IRType::Unknown);
                if types.all(|t| t == first) {
                    first
                } else {
                    IRType::Unknown
                }
            };
            let (k, v) = (of(&keys), of(&values));
            if scalar(&k) && scalar(&v) {
                IRType::Dict(Box::new(k), Box::new(v))
            } else if k == IRType::String
                && has_any_runtime(ctx)
                && literal_mixes_types(&values, ctx)
            {
                // A record of values of several types: `dict[str, Any]`.
                IRType::Dict(Box::new(k), Box::new(crate::ir::dynamic::any_type()))
            } else {
                IRType::Unknown
            }
        }
        IRExpr::FunctionCall { function_name, .. } if function_name == "float" => IRType::Float,
        IRExpr::FunctionCall { function_name, .. }
            if matches!(function_name.as_str(), "ord" | "hash")
                && ctx.get_function_info(function_name).is_none() =>
        {
            IRType::Int
        }
        // `tuple(iterable)`, a list read as a tuple.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == crate::ir::AS_TUPLE_FN => {
            match arguments.first().map(|a| infer_value_type(a, ctx)) {
                Some(IRType::List(e)) => IRType::VarTuple(e),
                _ => IRType::VarTuple(Box::new(IRType::Unknown)),
            }
        }
        IRExpr::FunctionCall { function_name, .. }
            if function_name == "bytes" && ctx.get_function_info(function_name).is_none() =>
        {
            IRType::Bytes
        }
        // The builtins that answer a str.
        IRExpr::FunctionCall { function_name, .. }
            if matches!(
                function_name.as_str(),
                "str" | "repr" | "ascii" | "format" | "chr" | "__percent_field"
            ) && ctx.get_function_info(function_name).is_none() =>
        {
            IRType::String
        }
        // `sorted(x)` is a list of what iterating `x` yields: a dict's keys,
        // a sequence's or set's elements, a string's characters.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if matches!(function_name.as_str(), "sorted" | "__sorted_desc")
            && ctx.get_function_info(function_name).is_none() =>
        {
            let elem = match arguments.first().map(|a| infer_value_type(a, ctx)) {
                Some(IRType::List(e) | IRType::VarTuple(e) | IRType::Set(e)) => *e,
                Some(IRType::Dict(k, _)) => *k,
                Some(IRType::Tuple(members)) => match members.first() {
                    Some(first) if members.iter().all(|m| m == first) => first.clone(),
                    _ => IRType::Unknown,
                },
                Some(IRType::String) => IRType::String,
                // A `collections` class iterates as what it holds: a
                // mapping's keys, a deque's elements.
                Some(IRType::Class(class)) => crate::ir::collections::spec::parse(&class)
                    .and_then(|(_, args)| args.into_iter().next())
                    .unwrap_or(IRType::Unknown),
                _ => IRType::Unknown,
            };
            if matches!(elem, IRType::Unknown) {
                IRType::Unknown
            } else {
                IRType::List(Box::new(elem))
            }
        }
        // A walk's next position, and the element at one.
        IRExpr::FunctionCall { function_name, .. } if function_name == crate::ir::WALK_NEXT_FN => {
            IRType::Int
        }
        // `any()` / `all()` of a generator expression.
        IRExpr::FunctionCall { function_name, .. }
            if function_name == crate::ir::ANY_GEN_FN || function_name == crate::ir::ALL_GEN_FN =>
        {
            IRType::Bool
        }
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == crate::ir::WALK_AT_FN => arguments
            .first()
            .map(|c| walked_element(&infer_value_type(c, ctx)))
            .unwrap_or(IRType::Unknown),
        // A dict loop's key or value (see `ir::dict_views`).
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == crate::ir::DICT_KEY_AT_FN
            || function_name == crate::ir::DICT_VAL_AT_FN =>
        {
            match arguments.first().map(|d| infer_value_type(d, ctx)) {
                Some(IRType::Dict(k, _)) if function_name == crate::ir::DICT_KEY_AT_FN => *k,
                Some(IRType::Dict(_, v)) => *v,
                _ => IRType::Unknown,
            }
        }
        // Builtins whose result is a float when their arguments are.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if matches!(function_name.as_str(), "min" | "max" | "abs")
            && ctx.get_function_info(function_name).is_none() =>
        {
            match arguments.first().map(|a| infer_value_type(a, ctx)) {
                Some(t @ (IRType::Float | IRType::String)) => t,
                // `min(xs)` answers one of the elements.
                Some(IRType::List(e) | IRType::VarTuple(e))
                    if function_name != "abs" && matches!(*e, IRType::Float | IRType::String) =>
                {
                    *e
                }
                _ => IRType::Unknown,
            }
        }
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == "round"
            && arguments.len() == 2
            && ctx.get_function_info("round").is_none() =>
        {
            IRType::Float
        }
        // `total = sum(xs)` over floats (or from a float start) is a float,
        // which the local it is stored in needs: an i32 local took the f64
        // and the module failed to validate.
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == "sum" && ctx.get_function_info("sum").is_none() => {
            let start = arguments.get(1).map(|s| match s {
                IRExpr::Keyword { value, .. } => value.as_ref(),
                other => other,
            });
            let float_start = start.is_some_and(|s| {
                matches!(s, IRExpr::Const(IRConstant::Float(_)))
                    || matches!(infer_value_type(s, ctx), IRType::Float)
            });
            match arguments.first().map(|a| infer_iterable_elem_type(a, ctx)) {
                Some(IRType::Float) => IRType::Float,
                _ if float_start => IRType::Float,
                _ => IRType::Unknown,
            }
        }
        // `open()` yields a file handle; its local must be typed so file
        // method calls dispatch to the host I/O lowering.
        IRExpr::FunctionCall { function_name, .. }
            if function_name == "open" && ctx.get_function_info("open").is_none() =>
        {
            IRType::File
        }
        // `c = C()` types the local as an instance, which is what lets a later
        // `c.method()` resolve the class it belongs to.
        IRExpr::FunctionCall { function_name, .. }
            if ctx.get_class_info(function_name).is_some() =>
        {
            IRType::Class(function_name.clone())
        }
        IRExpr::FunctionCall { function_name, .. } if function_name == "cls" => {
            match infer_value_type(&IRExpr::Variable(function_name.clone()), ctx) {
                IRType::ClassRef(class) | IRType::Class(class) => IRType::Class(class),
                _ => IRType::Unknown,
            }
        }
        IRExpr::FunctionCall {
            function_name,
            arguments,
        } if function_name == crate::ir::CONSTRUCT_LIKE_FN => arguments
            .first()
            .map_or(IRType::Unknown, |like| infer_value_type(like, ctx)),
        IRExpr::FunctionCall { function_name, .. } => match ctx.get_function_info(function_name) {
            // A call answers its function's return type; None is no value.
            Some(f) => Some(f.return_type.clone())
                .filter(|t| !matches!(t, IRType::None))
                .unwrap_or(IRType::Unknown),
            // A call through a closure value answers its signature's result.
            None => match closure_value_type(function_name, ctx) {
                Some(IRType::Callable { return_type, .. }) => *return_type,
                _ => IRType::Unknown,
            },
        },
        IRExpr::CellLoad { cell } => ctx
            .cell_types
            .borrow()
            .get(cell)
            .cloned()
            .unwrap_or(IRType::Unknown),
        IRExpr::ClosureMake { lambda_name, .. } => closure_signature(lambda_name, ctx),
        IRExpr::RangeCall { .. } => IRType::Range,
        // An unannotated local assigned from a method call takes the method's
        // declared return type. Without this an f64-returning method stored
        // into an i32 local produced a module Binaryen rejected outright.
        IRExpr::MethodCall {
            object,
            method_name,
            ..
        } => method_return_type(object, method_name, ctx).unwrap_or(IRType::Unknown),
        _ => IRType::Unknown,
    }
}

/// The type of a closure over the lifted function `lambda`: its signature,
/// less the trailing environment.
pub(crate) fn closure_signature(lambda: &str, ctx: &CompilationContext) -> IRType {
    match ctx.get_function_info(lambda) {
        Some(info) => IRType::Callable {
            params: info.param_types[..info.param_types.len().saturating_sub(1)].to_vec(),
            return_type: Box::new(info.return_type.clone()),
        },
        None => IRType::Callable {
            params: Vec::new(),
            return_type: Box::new(IRType::Unknown),
        },
    }
}

/// The static type of the variable `name` when it is called as a closure: a
/// local, or the cell of one a closure captures.
fn closure_value_type(name: &str, ctx: &CompilationContext) -> Option<IRType> {
    if let Some(info) = ctx.get_local_info(name) {
        return Some(info.var_type.clone());
    }
    ctx.cell_types
        .borrow()
        .get(&crate::ir::cell_local(name))
        .cloned()
}

/// The type of the value a `a, b = value` statement unpacks, as far as the
/// scan can tell before any code is generated: everything
/// [`infer_value_type`] knows, plus a user function's declared return type,
/// `xs.pop()` and `xs[i]` on a typed list, and a typed local.
fn infer_unpack_source(value: &IRExpr, ctx: &CompilationContext) -> IRType {
    let direct = infer_value_type(value, ctx);
    if !matches!(direct, IRType::Unknown) {
        return direct;
    }
    let list_elem = |expr: &IRExpr| match expr {
        IRExpr::Variable(name) | IRExpr::Param(name) => match ctx.get_local_info(name) {
            Some(info) => match &info.var_type {
                IRType::List(e) | IRType::VarTuple(e) => Some(e.as_ref().clone()),
                _ => None,
            },
            None => None,
        },
        _ => None,
    };
    match value {
        IRExpr::FunctionCall { function_name, .. } => ctx
            .get_function_info(function_name)
            .map(|f| f.return_type.clone())
            .unwrap_or(IRType::Unknown),
        IRExpr::MethodCall {
            object,
            method_name,
            ..
        } if method_name == "pop" => list_elem(object).unwrap_or(IRType::Unknown),
        IRExpr::Indexing { container, .. } => list_elem(container).unwrap_or(IRType::Unknown),
        IRExpr::Param(name) => ctx
            .get_local_info(name)
            .map(|info| info.var_type.clone())
            .unwrap_or(IRType::Unknown),
        _ => IRType::Unknown,
    }
}

/// `a, *b = s` for a str or bytes `s`: the list of its characters or byte
/// values it unpacks as, the comprehension `list(s)` lowers to. The scan
/// reserves its locals from the same expression, which codegen then emits.
fn unpack_listed(value: &IRExpr, ctx: &CompilationContext) -> Option<IRExpr> {
    let item = match infer_unpack_source(value, ctx) {
        IRType::String => "__unpack_char",
        IRType::Bytes => "__unpack_byte",
        _ => return None,
    };
    Some(IRExpr::Comprehension {
        kind: crate::ir::IRComprehensionKind::List,
        element: Box::new(IRExpr::Variable(item.to_string())),
        value: None,
        generators: vec![crate::ir::IRGenerator {
            targets: vec![item.to_string()],
            iterable: value.clone(),
            conditions: Vec::new(),
        }],
    })
}

/// What a value unpacks as: a str as its characters, bytes as their byte
/// values, anything else as itself.
fn unpacked_sequence(source: IRType) -> IRType {
    match source {
        IRType::String => IRType::List(Box::new(IRType::String)),
        IRType::Bytes => IRType::List(Box::new(IRType::Int)),
        other => other,
    }
}

/// The type of target `i` of `count` when unpacking a value of type `source`.
pub(crate) fn unpack_member_type(
    source: &IRType,
    i: usize,
    count: usize,
    starred: Option<usize>,
) -> IRType {
    match source {
        IRType::Tuple(members) if starred.is_none() && members.len() == count => members[i].clone(),
        IRType::Tuple(members) if starred.is_some() => {
            let star = starred.unwrap_or(0);
            let after = count - 1 - star;
            if i < star {
                members.get(i).cloned().unwrap_or(IRType::Unknown)
            } else {
                members
                    .len()
                    .checked_sub(after - (i - star - 1))
                    .and_then(|j| members.get(j).cloned())
                    .unwrap_or(IRType::Unknown)
            }
        }
        IRType::List(elem) | IRType::VarTuple(elem) => elem.as_ref().clone(),
        _ => IRType::Unknown,
    }
}

/// Declared return type of `object.method()`, when the receiver's class is
/// known. Inherited methods are registered under the class that defines them,
/// so the lookup goes through `method_owner` the same way codegen's dispatch
/// does.
fn method_return_type(
    object: &IRExpr,
    method_name: &str,
    ctx: &CompilationContext,
) -> Option<IRType> {
    // A string method's result is fixed by the method.
    if matches!(infer_value_type(object, ctx), IRType::String) {
        return match method_name {
            "upper" | "lower" | "strip" | "lstrip" | "rstrip" | "capitalize" | "title"
            | "casefold" | "swapcase" | "replace" | "join" | "center" | "ljust" | "rjust"
            | "zfill" | "format" | "removeprefix" | "removesuffix" | "expandtabs" => {
                Some(IRType::String)
            }
            "find" | "rfind" | "index" | "rindex" | "count" => Some(IRType::Int),
            "encode" => Some(IRType::Bytes),
            "startswith" | "endswith" | "isdigit" | "isalpha" | "isalnum" | "isspace"
            | "isupper" | "islower" | "isnumeric" | "isdecimal" | "istitle" | "isascii"
            | "isprintable" | "isidentifier" => Some(IRType::Bool),
            "split" | "rsplit" | "splitlines" => Some(IRType::List(Box::new(IRType::String))),
            _ => None,
        };
    }
    let class_name = match infer_value_type(object, ctx) {
        IRType::Class(class_name) | IRType::ClassRef(class_name) => class_name,
        // The dict and list methods whose result's type follows from the
        // collection's.
        IRType::Dict(k, v) => {
            return match method_name {
                "keys" => Some(IRType::List(k)),
                "values" => Some(IRType::List(v)),
                "items" => Some(IRType::List(Box::new(IRType::Tuple(vec![*k, *v])))),
                "copy" => Some(IRType::Dict(k, v)),
                "pop" | "setdefault" => Some(*v),
                "popitem" => Some(IRType::Tuple(vec![*k, *v])),
                _ => None,
            }
        }
        IRType::List(e) => {
            return match method_name {
                "copy" => Some(IRType::List(e)),
                "pop" => Some(*e),
                "index" | "count" => Some(IRType::Int),
                _ => None,
            }
        }
        _ => return None,
    };
    let class_info = ctx.get_class_info(&class_name)?;
    let owner = class_info
        .method_owner
        .get(method_name)
        .cloned()
        .unwrap_or(class_name);
    Some(
        ctx.get_function_info(&format!("{owner}::{method_name}"))?
            .return_type
            .clone(),
    )
}

/// Fill an element-less collection annotation from the assigned value's
/// inferred type. A bare `xs: list = [1.5, 2.5]` annotates as `List(Unknown)`,
/// which would lose the float element type that `List[float]` carries and bind
/// `for x in xs` as an i32. Anything the annotation states concretely wins.
fn refine_annotation(annotated: IRType, inferred: &IRType) -> IRType {
    match (&annotated, inferred) {
        (IRType::List(elem), IRType::List(_)) | (IRType::Set(elem), IRType::Set(_))
            if **elem == IRType::Unknown =>
        {
            inferred.clone()
        }
        _ => annotated,
    }
}

/// Element type of a collection literal: the type shared by every element, or
/// `Unknown` for an empty or mixed literal. A mixed literal has no single WASM
/// slot width, so it keeps the i32 default rather than mis-typing some elements.
/// The type of an element of a collection literal. An int or bool literal is
/// its type here, as a dict literal's are, though elsewhere the inference
/// leaves it to code generation: code generation builds the collection with
/// that type, and a scan that typed it unknown named the locals it reserves
/// after another type (`dict([("a", 1)])` panicked on its pair local).
fn literal_member_type(e: &IRExpr, ctx: &CompilationContext) -> IRType {
    match e {
        IRExpr::Const(IRConstant::Int(_)) => IRType::Int,
        IRExpr::Const(IRConstant::Bool(_)) => IRType::Bool,
        IRExpr::UnaryOp {
            op: crate::ir::IRUnaryOp::Neg,
            operand,
        } if matches!(**operand, IRExpr::Const(IRConstant::Int(_))) => IRType::Int,
        other => infer_value_type(other, ctx),
    }
}

fn literal_elem_type(elems: &[IRExpr], ctx: &CompilationContext) -> IRType {
    let mut types = elems.iter().map(|e| literal_member_type(e, ctx));
    let Some(first) = types.next() else {
        return IRType::Unknown;
    };
    // A conflict anywhere leaves the whole literal to code generation, which
    // unifies instances to their common base: an unknown taken up again by
    // a later element typed `[Sq(), Tri(), Sq()]` as a list of `Sq`, and
    // `Tri`'s method was dispatched as `Sq`'s.
    // With the dynamic-value runtime, a literal mixing types holds `Any`
    // values (`ir::dynamic`), as code generation builds it.
    types
        .try_fold(first, |acc, t| unify_scanned(&acc, &t, ctx))
        .unwrap_or_else(|| {
            if has_any_runtime(ctx) {
                crate::ir::dynamic::any_type()
            } else {
                IRType::Unknown
            }
        })
}

/// Whether the dynamic-value runtime (`ir::dynamic`) is in this module.
pub(crate) fn has_any_runtime(ctx: &CompilationContext) -> bool {
    // A scratch context (return inference) has the runtime's functions but
    // not yet its classes.
    ctx.get_class_info(crate::ir::dynamic::ANY_CLASS).is_some()
        || ctx.get_function_info("__any_of_int").is_some()
}

/// Whether the elements of a collection literal have no one type the scan
/// can see, so the literal holds dynamic values (`[1, "a"]`).
pub(crate) fn literal_mixes_types(elems: &[IRExpr], ctx: &CompilationContext) -> bool {
    let mut types = elems.iter().map(|e| literal_member_type(e, ctx));
    let Some(first) = types.next() else {
        return false;
    };
    types
        .try_fold(first, |acc, t| unify_scanned(&acc, &t, ctx))
        .is_none()
}

/// The one type two elements of a literal share, where a part one does not
/// know takes the other's (`[[], [0]]` is a `list[list[int]]`) and two
/// instances their nearest common base, as code generation unifies them, or
/// `None` when they differ. An unknown never takes a float, whose width
/// differs.
fn unify_scanned(a: &IRType, b: &IRType, ctx: &CompilationContext) -> Option<IRType> {
    let both = |x: &IRType, y: &IRType| unify_scanned(x, y, ctx).map(Box::new);
    Some(match (a, b) {
        _ if a == b => a.clone(),
        (IRType::Unknown, t) | (t, IRType::Unknown) if *t != IRType::Float => t.clone(),
        (IRType::Class(x), IRType::Class(y)) => IRType::Class(ctx.common_base(x, y)?),
        (IRType::List(x), IRType::List(y)) => IRType::List(both(x, y)?),
        (IRType::Set(x), IRType::Set(y)) => IRType::Set(both(x, y)?),
        (IRType::VarTuple(x), IRType::VarTuple(y)) => IRType::VarTuple(both(x, y)?),
        (IRType::Dict(k1, v1), IRType::Dict(k2, v2)) => IRType::Dict(both(k1, k2)?, both(v1, v2)?),
        (IRType::Tuple(xs), IRType::Tuple(ys)) if xs.len() == ys.len() => IRType::Tuple(
            xs.iter()
                .zip(ys)
                .map(|(x, y)| unify_scanned(x, y, ctx))
                .collect::<Option<Vec<_>>>()?,
        ),
        _ => return None,
    })
}

/// Best-effort element type of a `for`-loop iterable, used to decide whether the
/// loop variable must be an f64 local. Literal iterables and collection locals
/// whose element type the assignment scan resolved (including
/// `for x in <float-list-variable>`) are recognised; anything else is `Unknown`,
/// which keeps the i32 binding.
fn infer_iterable_elem_type(iterable: &IRExpr, ctx: &CompilationContext) -> IRType {
    // `sys.stdin`'s lines are strs.
    if crate::compiler::host::std_stream(ctx, iterable) == Some(0) {
        return IRType::String;
    }
    // A tuple's members, when they share a type (a walk reads them as one).
    let tuple_member = |members: &[IRType]| match members.first() {
        Some(first) if members.iter().all(|m| m == first) => first.clone(),
        _ => IRType::Unknown,
    };
    match iterable {
        // A range's elements are ints.
        IRExpr::RangeCall { .. } => IRType::Int,
        IRExpr::ListLiteral(elems) | IRExpr::SetLiteral(elems) | IRExpr::TupleLiteral(elems) => {
            literal_elem_type(elems, ctx)
        }
        // A local, else a module global (as a start with statements reads one).
        IRExpr::Variable(name) => match ctx
            .get_local_info(name)
            .map(|i| i.var_type.clone())
            .or_else(|| ctx.module_global_types.get(name).cloned())
        {
            Some(IRType::List(t)) | Some(IRType::Set(t)) | Some(IRType::VarTuple(t)) => *t,
            Some(IRType::Tuple(members)) => tuple_member(&members),
            // A str's characters are strs.
            Some(IRType::String) => IRType::String,
            // `for k in d` binds the dict's keys.
            Some(IRType::Dict(k, _)) => *k,
            _ => IRType::Unknown,
        },
        // `for c, w in top_words(...)`: the callee's declared return type.
        // Without this a comprehension over a call binds untyped targets, so a
        // string member rendered as its pointer inside an f-string.
        // A builtin's result as the scan types it (`sorted(d)`).
        IRExpr::FunctionCall { function_name, .. } => {
            let result = match ctx.get_function_info(function_name) {
                Some(f) => f.return_type.clone(),
                None => infer_value_type(iterable, ctx),
            };
            match result {
                IRType::List(t) | IRType::Set(t) | IRType::VarTuple(t) => *t,
                IRType::Dict(k, _) => *k,
                _ => IRType::Unknown,
            }
        }
        // `for x in self.items`: the field's declared element type.
        IRExpr::Attribute { object, attribute } => {
            // The object as the scan types it: a local, a parameter, or a
            // variable a closure captures (read through its cell).
            let IRType::Class(owner) = infer_value_type(object, ctx) else {
                return IRType::Unknown;
            };
            match lookup_field(ctx, &owner, attribute).map(|(_, ty)| ty) {
                Some(IRType::List(t)) | Some(IRType::Set(t)) | Some(IRType::VarTuple(t)) => *t,
                Some(IRType::String) => IRType::String,
                Some(IRType::Dict(k, _)) => *k,
                Some(IRType::Tuple(members)) => tuple_member(&members),
                _ => IRType::Unknown,
            }
        }
        // A comprehension's elements, once its own targets are typed.
        IRExpr::Comprehension { .. } => match infer_value_type(iterable, ctx) {
            IRType::List(t) | IRType::Set(t) => *t,
            IRType::Dict(k, _) => *k,
            _ => IRType::Unknown,
        },
        // A slice holds the elements of what it was taken from
        // (`for v in smooth(xs)[2:-2]`).
        IRExpr::Slicing { container, .. } => infer_iterable_elem_type(container, ctx),
        other => match infer_value_type(other, ctx) {
            IRType::String => IRType::String,
            // A call's or a method's declared result.
            IRType::List(t) | IRType::Set(t) | IRType::VarTuple(t)
                if matches!(other, IRExpr::MethodCall { .. }) =>
            {
                *t
            }
            IRType::Dict(k, _) if matches!(other, IRExpr::MethodCall { .. }) => *k,
            IRType::Tuple(members) if matches!(other, IRExpr::MethodCall { .. }) => {
                tuple_member(&members)
            }
            _ => IRType::Unknown,
        },
    }
}

/// Resolve a function's WASM result type. An explicit annotation wins; otherwise
/// the type is inferred from the body's `return` statements so that, e.g., a
/// function returning `math.pi` gets an f64 result instead of a default i32 (an
/// f64 return value into an i32 result fails validation and aborts Binaryen).
///
/// `known_returns` carries the already-resolved return types of other functions
/// so a `return some_call()` resolves; callees defined earlier are resolved
/// first, and a second resolution pass handles forward references.
pub(crate) fn resolve_return_type(
    ir_func: &IRFunction,
    known_returns: &std::collections::HashMap<String, IRType>,
    known_params: &std::collections::HashMap<String, Vec<IRType>>,
    capture_types: &crate::compiler::closures::CaptureTypes,
) -> IRType {
    if !matches!(ir_func.return_type, IRType::Unknown) {
        return ir_func.return_type.clone();
    }

    // Build a scratch context with the params and known function return types,
    // then run the local scan so local types (including float stdlib constants)
    // are available to the return-expression inference.
    let mut ctx = CompilationContext::new();
    for (name, ret) in known_returns {
        let params = known_params.get(name).cloned().unwrap_or_default();
        ctx.add_function(name, 0, params, ret.clone());
    }
    for param in &ir_func.params {
        ctx.add_local(&param.name, param.param_type.clone());
    }
    // A closure's environment cells hold what its creator stores in them.
    if let Some(cells) = capture_types.get(&ir_func.name) {
        *ctx.cell_types.borrow_mut() = cells.clone();
    }
    ctx.for_loop_seq = 0;
    ctx.scanning.set(true);
    scan_and_allocate_locals(&ir_func.body, &mut ctx);
    ctx.scanning.set(false);

    let mut inferred = IRType::Unknown;
    collect_return_type(&ir_func.body, &ctx, &mut inferred);
    // A record returned as a dict literal whose values the scan cannot type
    // here (they read module globals or instances' fields): its values are
    // held as dynamic values (`return {"id": n, "name": item.name}`).
    if inferred == IRType::Unknown && returns_str_keyed_record(&ir_func.body) {
        return IRType::Dict(
            Box::new(IRType::String),
            Box::new(crate::ir::dynamic::any_type()),
        );
    }
    inferred
}

/// Whether a body returns a non-empty dict literal whose keys are all str
/// constants.
fn returns_str_keyed_record(body: &IRBody) -> bool {
    body.statements.iter().any(|stmt| match stmt {
        IRStatement::Return(Some(IRExpr::DictLiteral(entries))) => {
            !entries.is_empty()
                && entries
                    .iter()
                    .all(|(k, _)| matches!(k, IRExpr::Const(IRConstant::String(_))))
        }
        IRStatement::If {
            then_body,
            else_body,
            ..
        } => {
            returns_str_keyed_record(then_body)
                || else_body
                    .as_ref()
                    .is_some_and(|b| returns_str_keyed_record(b))
        }
        IRStatement::While { body, .. } | IRStatement::For { body, .. } => {
            returns_str_keyed_record(body)
        }
        _ => false,
    })
}

/// Fold the inferred types of a body's `return` expressions into `out`. A float
/// return forces an f64 result; otherwise the first concrete type seen wins.
fn collect_return_type(body: &IRBody, ctx: &CompilationContext, out: &mut IRType) {
    for stmt in &body.statements {
        match stmt {
            IRStatement::Return(Some(expr)) => {
                let t = infer_value_type(expr, ctx);
                if t == IRType::Float {
                    *out = IRType::Float;
                } else if matches!(out, IRType::Unknown) && !matches!(t, IRType::Unknown) {
                    *out = t;
                }
            }
            IRStatement::If {
                then_body,
                else_body,
                ..
            } => {
                collect_return_type(then_body, ctx, out);
                if let Some(else_body) = else_body {
                    collect_return_type(else_body, ctx, out);
                }
            }
            IRStatement::While { body, .. } => collect_return_type(body, ctx, out),
            IRStatement::For { body, .. } => collect_return_type(body, ctx, out),
            _ => {}
        }
    }
}

/// The type a comprehension's target is given for the element it binds: an
/// f64 element needs an f64 local, a string a `String` local with its length
/// companion, and a tuple, collection, or instance the type its reads (and a
/// set's or dict's hashing of it) go by. Anything else is an untyped word.
fn comp_target_type(elem: IRType) -> IRType {
    match elem {
        ty @ (IRType::Float | IRType::String | IRType::Bytes | IRType::Int | IRType::Bool) => ty,
        class @ IRType::Class(_) => class,
        // An optional instance: its pointer or 0.
        IRType::Optional(inner) if matches!(*inner, IRType::Class(_)) => IRType::Optional(inner),
        IRType::JsProxy => IRType::JsProxy,
        ty @ (IRType::Tuple(_)
        | IRType::VarTuple(_)
        | IRType::List(_)
        | IRType::Set(_)
        | IRType::Dict(_, _)) => ty,
        _ => IRType::Unknown,
    }
}

/// Reserve the helper locals a comprehension needs (result pointer, write
/// index, capacity, iterator state per generator, and the generator target
/// variables themselves), then recurse into its subexpressions one nesting
/// level deeper. Locals are keyed by comprehension nesting depth — codegen
/// tracks the same depth in `ctx.comp_depth` — so sibling comprehensions share
/// a depth's locals (their evaluations never overlap) while nested ones get
/// their own.
fn scan_expr_locals(expr: &IRExpr, ctx: &mut CompilationContext, depth: u32) {
    if let Some(rewritten) = crate::compiler::dunders::rewrite(expr, ctx) {
        return scan_expr_locals(&rewritten, ctx, depth);
    }
    match expr {
        // A closure environment read touches no locals of its own.
        IRExpr::EnvRead { .. } | IRExpr::CellNew | IRExpr::CellLoad { .. } => {}
        IRExpr::CellStore { value, .. } => scan_expr_locals(value, ctx, 0),
        IRExpr::Keyword { value, .. } => scan_expr_locals(value, ctx, depth),
        IRExpr::Comprehension {
            kind,
            element,
            value,
            generators,
        } => {
            ensure_local(ctx, &comp_local_name("res", depth), IRType::Int);
            ensure_local(ctx, &comp_local_name("widx", depth), IRType::Int);
            ensure_local(ctx, &comp_local_name("cap", depth), IRType::Int);
            ensure_local(ctx, &comp_local_name("elem", depth), IRType::Int);
            if matches!(kind, crate::ir::IRComprehensionKind::Set) {
                ensure_local(ctx, &comp_local_name("mask", depth), IRType::Int);
                ensure_local(ctx, &comp_local_name("hidx", depth), IRType::Int);
                ensure_local(ctx, &comp_local_name("bkt", depth), IRType::Int);
            }
            for (g, generator) in generators.iter().enumerate() {
                ensure_local(ctx, &comp_gen_local_name("ptr", depth, g), IRType::Int);
                ensure_local(ctx, &comp_gen_local_name("idx", depth, g), IRType::Int);
                ensure_local(ctx, &comp_gen_local_name("len", depth, g), IRType::Int);
                ensure_local(ctx, &comp_gen_local_name("mark", depth, g), IRType::Int);
                // The key a dict walk bound last (a root, as it may be a str)
                // and a float key's high word.
                ensure_local(ctx, &comp_gen_local_name("key", depth, g), IRType::Unknown);
                ensure_local(ctx, &comp_gen_local_name("khi", depth, g), IRType::Int);
                // The iterable first: a comprehension inside it types its own
                // target, which the element type here may be read through.
                scan_expr_locals(&generator.iterable, ctx, depth + 1);
                // The loop target binds each element, so a float iterable needs
                // an f64 local (same rule as the `for` statement's target).
                if let [target] = generator.targets.as_slice() {
                    // The target takes the element's type where it can be
                    // inferred: an f64 element needs an f64 local, and a string
                    // element needs a `String` local so `len(w)` reads the
                    // companion length rather than treating the offset as a
                    // collection pointer.
                    let elem = infer_iterable_elem_type(&generator.iterable, ctx);
                    ensure_local(ctx, target, comp_target_type(elem));
                    // A string element binds as an (offset, length) pair, and
                    // the local vector is fixed before codegen runs, so the
                    // companion has to be reserved here even though the element
                    // type is not known until then.
                    ensure_local(ctx, &strlen_local_name(target), IRType::Int);
                } else {
                    // `for k, v in pairs`: each target takes its own position's
                    // type, by the same rule as a single target. A member left
                    // untyped was a word: a tuple key bound that way was hashed
                    // by its address where `in` hashes it by value, so a set or
                    // dict comprehension keyed by it could not find its own
                    // elements.
                    let elem = infer_iterable_elem_type(&generator.iterable, ctx);
                    let count = generator.targets.len();
                    for (j, target) in generator.targets.iter().enumerate() {
                        // A name bound twice (`_, x, _`) keeps its last value,
                        // so its last position types it, and codegen binds
                        // only that one.
                        if generator.targets[j + 1..].contains(target) {
                            continue;
                        }
                        let member = unpack_member_type(&elem, j, count, None);
                        ensure_local(ctx, target, comp_target_type(member));
                        // A string element binds as an (offset, length) pair,
                        // and the local vector is fixed before codegen runs, so
                        // the companion has to be reserved here even though the
                        // element type is not known until then.
                        ensure_local(ctx, &strlen_local_name(target), IRType::Int);
                    }
                }
                for condition in &generator.conditions {
                    scan_expr_locals(condition, ctx, depth + 1);
                }
            }
            scan_expr_locals(element, ctx, depth + 1);
            if let Some(value) = value {
                scan_expr_locals(value, ctx, depth + 1);
            }
        }
        // A module-level variable read is inlined as its initializer at
        // codegen, so any comprehension inside that initializer needs its
        // locals reserved here too. Locals shadow module vars, and a module
        // var's initializer cannot reference itself, so one level of lookup
        // (with the recursion below) suffices.
        IRExpr::Variable(name) => {
            if ctx.get_local_index(name).is_none() && !ctx.module_global_index.contains_key(name) {
                if let Some((_, init)) = ctx.get_module_var(name) {
                    let init = init.clone();
                    scan_expr_locals(&init, ctx, depth);
                }
            }
        }
        IRExpr::Const(_) | IRExpr::Param(_) => {}
        IRExpr::BinaryOp { left, right, .. }
        | IRExpr::CompareOp { left, right, .. }
        | IRExpr::BoolOp { left, right, .. } => {
            scan_expr_locals(left, ctx, depth);
            scan_expr_locals(right, ctx, depth);
        }
        IRExpr::UnaryOp { operand, .. } => scan_expr_locals(operand, ctx, depth),
        IRExpr::Conditional {
            condition,
            body,
            orelse,
        } => {
            scan_expr_locals(condition, ctx, depth);
            scan_expr_locals(body, ctx, depth);
            scan_expr_locals(orelse, ctx, depth);
        }
        IRExpr::FunctionCall { arguments, .. } => {
            for arg in arguments {
                scan_expr_locals(arg, ctx, depth);
            }
        }
        IRExpr::ListLiteral(items) | IRExpr::SetLiteral(items) | IRExpr::TupleLiteral(items) => {
            for item in items {
                scan_expr_locals(item, ctx, depth);
            }
        }
        IRExpr::DictLiteral(entries) => {
            for (key, value) in entries {
                scan_expr_locals(key, ctx, depth);
                scan_expr_locals(value, ctx, depth);
            }
        }
        IRExpr::Indexing { container, index } => {
            scan_expr_locals(container, ctx, depth);
            scan_expr_locals(index, ctx, depth);
        }
        IRExpr::Slicing {
            container,
            start,
            end,
            step,
        } => {
            scan_expr_locals(container, ctx, depth);
            for bound in [start, end, step].into_iter().flatten() {
                scan_expr_locals(bound, ctx, depth);
            }
        }
        IRExpr::Attribute { object, .. } => scan_expr_locals(object, ctx, depth),
        IRExpr::MethodCall {
            object, arguments, ..
        } => {
            scan_expr_locals(object, ctx, depth);
            for arg in arguments {
                scan_expr_locals(arg, ctx, depth);
            }
        }
        IRExpr::DynamicImportExpr { module_name } => scan_expr_locals(module_name, ctx, depth),
        IRExpr::RangeCall { start, stop, step } => {
            for bound in [start, step].into_iter().flatten() {
                scan_expr_locals(bound, ctx, depth);
            }
            scan_expr_locals(stop, ctx, depth);
        }
        IRExpr::Lambda { body, .. } => scan_expr_locals(body, ctx, depth),
        // Captured names reference existing locals; nothing to reserve.
        IRExpr::ClosureMake { .. } => {}
    }
}

/// Run [`scan_expr_locals`] over every expression embedded in a statement.
/// Nested statement bodies are *not* visited here — `scan_and_allocate_locals`
/// already recurses into them and calls this for each inner statement.
fn scan_stmt_exprs(stmt: &IRStatement, ctx: &mut CompilationContext) {
    match stmt {
        // A str or bytes unpacks through the list codegen builds of it.
        IRStatement::TupleUnpack { value, .. } => match unpack_listed(value, ctx) {
            Some(listed) => scan_expr_locals(&listed, ctx, 0),
            None => scan_expr_locals(value, ctx, 0),
        },
        IRStatement::Return(Some(expr))
        | IRStatement::Expression(expr)
        | IRStatement::Assign { value: expr, .. }
        | IRStatement::AugAssign { value: expr, .. }
        | IRStatement::If {
            condition: expr, ..
        }
        | IRStatement::While {
            condition: expr, ..
        }
        | IRStatement::For { iterable: expr, .. }
        | IRStatement::Raise {
            exception: Some(expr),
            ..
        }
        | IRStatement::With {
            context_expr: expr, ..
        }
        | IRStatement::DynamicImport {
            module_name: expr, ..
        }
        | IRStatement::Yield { value: Some(expr) } => scan_expr_locals(expr, ctx, 0),
        IRStatement::AttributeAssign { object, value, .. }
        | IRStatement::AttributeAugAssign { object, value, .. } => {
            scan_expr_locals(object, ctx, 0);
            scan_expr_locals(value, ctx, 0);
        }
        IRStatement::IndexAssign {
            container,
            index,
            value,
        } => {
            scan_expr_locals(container, ctx, 0);
            scan_expr_locals(index, ctx, 0);
            scan_expr_locals(value, ctx, 0);
        }
        _ => {}
    }
}

/// A local reassigned to an instance of another class holds either one, so it
/// is typed as their nearest common base and a method call on it dispatches on
/// the instance's own class. It kept the first class, which ran that class's
/// method on the second (#128). Classes with no common base leave it untyped,
/// so a method call on it is refused. Only class-to-class reassignments change
/// anything; the local's slot width never does.
fn widen_class_local(target: &str, assigned: &IRType, ctx: &mut CompilationContext) {
    let IRType::Class(new) = assigned else {
        return;
    };
    let Some(IRType::Class(old)) = ctx.get_local_info(target).map(|info| info.var_type.clone())
    else {
        return;
    };
    if old == *new {
        return;
    }
    let widened = ctx
        .common_base(&old, new)
        .map_or(IRType::Unknown, IRType::Class);
    if let Some(info) = ctx.locals_map.get_mut(target) {
        info.var_type = widened;
    }
}

/// A value's type as the scan can tell it: `inferred`, or for a loop
/// variable the scan left untyped, what its loop binds.
fn scanned_type(value: &IRExpr, inferred: IRType, ctx: &CompilationContext) -> IRType {
    match (&inferred, value) {
        (IRType::Unknown, IRExpr::Variable(name)) => {
            ctx.loop_elements.get(name).cloned().unwrap_or(inferred)
        }
        _ => inferred,
    }
}

/// An empty collection takes the types of the first value stored in it, as
/// a literal takes its elements' (`seen = []`, then `seen.append(k)`; for a
/// dict, `d = {}`, then `d[k] = v`, whose key is `key`). Its elements had no
/// type, so a str stored in one was read back as an int word.
fn adopt_element(
    target: &str,
    key: Option<&IRType>,
    assigned: &IRType,
    ctx: &mut CompilationContext,
) {
    let known = |t: &IRType| !matches!(t, IRType::Unknown | IRType::Any | IRType::None);
    // A global of a start with statements takes them as a local does.
    let slot = match ctx.locals_map.get_mut(target) {
        Some(info) => &mut info.var_type,
        None if ctx.in_module_init && ctx.start_runs => {
            match ctx.module_global_types.get_mut(target) {
                Some(ty) => ty,
                None => return,
            }
        }
        None => return,
    };
    match slot {
        IRType::List(e) | IRType::Set(e) if matches!(**e, IRType::Unknown) && known(assigned) => {
            **e = assigned.clone();
        }
        IRType::Dict(k, v) => {
            if let Some(key) = key.filter(|key| known(key)) {
                if matches!(**k, IRType::Unknown) {
                    **k = key.clone();
                }
            }
            if matches!(**v, IRType::Unknown) && known(assigned) {
                **v = assigned.clone();
            }
        }
        _ => {}
    }
}

/// The element-class counterpart of [`widen_class_local`]: a list, set, or
/// dict-value local of instances that is given an instance of another class
/// (`xs.append(Rect(...))` on `[Circle(...)]`) holds either, so its elements
/// are typed as the nearest common base.
fn widen_class_element(target: &str, assigned: &IRType, ctx: &mut CompilationContext) {
    let IRType::Class(new) = assigned else {
        return;
    };
    let Some(info) = ctx.get_local_info(target) else {
        return;
    };
    let element = match &info.var_type {
        IRType::List(e) | IRType::Set(e) | IRType::Dict(_, e) => e.as_ref(),
        _ => return,
    };
    let IRType::Class(old) = element else {
        return;
    };
    if old == new {
        return;
    }
    let widened = ctx
        .common_base(old, new)
        .map_or(IRType::Unknown, IRType::Class);
    if let Some(info) = ctx.locals_map.get_mut(target) {
        match &mut info.var_type {
            IRType::List(e) | IRType::Set(e) | IRType::Dict(_, e) => **e = widened,
            _ => {}
        }
    }
}

/// The names a body declares `global`, its nested blocks included.
pub(crate) fn global_declarations(body: &IRBody) -> Vec<String> {
    let mut names = Vec::new();
    for stmt in &body.statements {
        match stmt {
            IRStatement::Global(declared) => names.extend(declared.iter().cloned()),
            IRStatement::If {
                then_body,
                else_body,
                ..
            } => {
                names.extend(global_declarations(then_body));
                if let Some(else_body) = else_body {
                    names.extend(global_declarations(else_body));
                }
            }
            IRStatement::While { body, .. } | IRStatement::With { body, .. } => {
                names.extend(global_declarations(body));
            }
            IRStatement::For {
                body, else_body, ..
            } => {
                names.extend(global_declarations(body));
                if let Some(else_body) = else_body {
                    names.extend(global_declarations(else_body));
                }
            }
            IRStatement::TryExcept {
                try_body,
                except_handlers,
                finally_body,
            } => {
                names.extend(global_declarations(try_body));
                for handler in except_handlers {
                    names.extend(global_declarations(&handler.body));
                }
                if let Some(finally_body) = finally_body {
                    names.extend(global_declarations(finally_body));
                }
            }
            _ => {}
        }
    }
    names
}

/// Whether `ty` leaves a part of itself unknown (an empty collection's
/// elements).
fn has_unknown(ty: &IRType) -> bool {
    match ty {
        IRType::Unknown => true,
        IRType::List(e) | IRType::Set(e) | IRType::VarTuple(e) | IRType::Optional(e) => {
            has_unknown(e)
        }
        IRType::Dict(k, v) => has_unknown(k) || has_unknown(v),
        IRType::Tuple(ts) => ts.iter().any(has_unknown),
        _ => false,
    }
}

/// Whether an assignment to `target` stores into its module global.
fn assigns_module_global(ctx: &CompilationContext, target: &str) -> bool {
    (ctx.in_module_init || ctx.declared_globals.contains(target))
        && ctx.module_global_index.contains_key(target)
}

/// Scan the function body for variable declarations and allocate local variables
pub fn scan_and_allocate_locals(body: &IRBody, ctx: &mut CompilationContext) {
    for stmt in &body.statements {
        // As compiled: a special method's call, or a named tuple's tuple.
        let rewritten = crate::compiler::dunders::rewrite_statement(stmt, ctx);
        let stmt = rewritten.as_ref().unwrap_or(stmt);
        scan_stmt_exprs(stmt, ctx);
        // A variable a closure captures lives in a cell, whose type codegen
        // fixes at the first store. Record it here too, from the first store
        // whose value the scan can type, so a local computed from the
        // variable (`ranked = sorted(d, key=lambda k: d[k])`) is typed.
        if let IRStatement::Expression(IRExpr::CellStore { cell, value }) = stmt {
            let ty = infer_value_type(value, ctx);
            if !matches!(ty, IRType::Unknown) {
                ctx.cell_types
                    .borrow_mut()
                    .entry(cell.clone())
                    .or_insert(ty);
            }
        }
        let bound: Vec<&String> = match stmt {
            IRStatement::For { target, .. } => vec![target],
            IRStatement::TupleUnpack { targets, .. } => targets.iter().collect(),
            IRStatement::With {
                optional_vars: Some(name),
                ..
            } => vec![name],
            _ => Vec::new(),
        };
        for name in bound {
            if ctx.declared_globals.contains(name) {
                ctx.report(format!(
                    "the global '{name}' is bound by a loop, unpacking, or 'with' here, which \
                     is not supported. Hint: bind a local and assign it to '{name}'"
                ));
            }
        }
        match stmt {
            IRStatement::Assign {
                target,
                var_type,
                value,
            } if assigns_module_global(ctx, target) => {
                // In a start with statements, what follows reads the global at
                // the type its first assignment gives it: a loop over it types
                // its variable here, before code generation records the type.
                if ctx.in_module_init
                    && ctx.start_runs
                    && !ctx.module_global_types.contains_key(target)
                {
                    // An empty dict takes the types of what is stored in
                    // it, as a local does (`adopt_element`).
                    let inferred = match value {
                        IRExpr::DictLiteral(entries) if entries.is_empty() => {
                            IRType::Dict(Box::new(IRType::Unknown), Box::new(IRType::Unknown))
                        }
                        _ => infer_value_type(value, ctx),
                    };
                    let ty = var_type
                        .clone()
                        .filter(|t| !matches!(t, IRType::Unknown))
                        .map(|annotated| refine_annotation(annotated, &inferred))
                        .unwrap_or(inferred);
                    if !matches!(ty, IRType::Unknown) {
                        ctx.module_global_types.insert(target.clone(), ty);
                    }
                }
            }
            IRStatement::Assign {
                target,
                var_type,
                value,
            } => {
                if ctx.get_local_index(target).is_none() {
                    // Use the annotation if present; otherwise infer the type
                    // from the value so unannotated float locals become f64.
                    // An empty dict is one whose types its stores give it
                    // (`adopt_element`).
                    let inferred = match value {
                        IRExpr::DictLiteral(entries) if entries.is_empty() => {
                            IRType::Dict(Box::new(IRType::Unknown), Box::new(IRType::Unknown))
                        }
                        _ => infer_value_type(value, ctx),
                    };
                    let var_type = var_type
                        .clone()
                        .map(|annotated| refine_annotation(annotated, &inferred))
                        .unwrap_or(inferred);
                    // String/bytes locals carry an (offset, length) pair, so they
                    // need a companion local for the length. Reserve one for
                    // `Unknown` locals too: a stdlib call like `os.path.join`
                    // infers as `Unknown` here but is upgraded to `String` during
                    // codegen, and the companion can't be added after the local
                    // vector is fixed.
                    let needs_companion =
                        matches!(var_type, IRType::String | IRType::Bytes | IRType::Unknown);
                    ctx.add_local(target, var_type);
                    if needs_companion {
                        ctx.add_local(&strlen_local_name(target), IRType::Int);
                    }
                } else {
                    widen_class_local(target, &infer_value_type(value, ctx), ctx);
                }
            }
            IRStatement::TupleUnpack {
                targets,
                starred,
                value,
            } => {
                // Each target takes its member's type, which is what lets a
                // float member get an f64 local (it used to bind as its low 32
                // bits) and a string or tuple member be used as one.
                let source = unpacked_sequence(infer_unpack_source(value, ctx));
                // A loop's element unpacked (`for k, v in pairs`): what each
                // target binds, for an empty collection it is stored in.
                if let (IRType::Unknown, IRExpr::Variable(element)) = (&source, value) {
                    if let Some(bound) = ctx.loop_elements.get(element).cloned() {
                        for (i, target) in targets.iter().enumerate() {
                            if Some(i) != *starred {
                                let member = unpack_member_type(&bound, i, targets.len(), *starred);
                                if !matches!(member, IRType::Unknown | IRType::Any) {
                                    ctx.loop_elements.insert(target.clone(), member);
                                }
                            }
                        }
                    }
                }
                for (i, target) in targets.iter().enumerate() {
                    if ctx.get_local_index(target).is_none() {
                        // The starred target collects the middle elements as a
                        // list, so type it as one for later len()/indexing.
                        let ty = if Some(i) == *starred {
                            match &source {
                                IRType::List(e) | IRType::VarTuple(e) => IRType::List(e.clone()),
                                _ => IRType::List(Box::new(IRType::Unknown)),
                            }
                        } else {
                            unpack_member_type(&source, i, targets.len(), *starred)
                        };
                        ctx.add_local(target, ty);
                    }
                }
            }
            IRStatement::If {
                then_body,
                else_body,
                ..
            } => {
                scan_and_allocate_locals(then_body, ctx);
                if let Some(else_body) = else_body {
                    scan_and_allocate_locals(else_body, ctx);
                }
            }
            IRStatement::While { body, .. } => {
                scan_and_allocate_locals(body, ctx);
            }
            IRStatement::For {
                target,
                iterable,
                body,
                ..
            } if crate::compiler::js::walks_js(iterable, ctx) => {
                let seq = ctx.for_loop_seq;
                ctx.for_loop_seq += 1;
                let lowered = crate::compiler::js::lower_for(seq, target, iterable, body);
                scan_and_allocate_locals(&lowered, ctx);
            }
            IRStatement::For {
                target,
                iterable,
                body,
                else_body,
            } => {
                // Allocate the loop variable. Iterating a float collection binds
                // each element as an f64, so the loop variable must be a float
                // local; otherwise its WASM type (fixed here) would mismatch the
                // f64 the element load pushes. Only literal iterables are typed
                // confidently at scan time (list vars are still Unknown here), so
                // `for x in some_float_list` remains an i32 bind for now.
                let element = infer_iterable_elem_type(iterable, ctx);
                if !matches!(element, IRType::Unknown | IRType::Any) {
                    ctx.loop_elements.insert(target.clone(), element);
                }
                if ctx.get_local_index(target).is_none() {
                    let target_ty = match infer_iterable_elem_type(iterable, ctx) {
                        IRType::Float => IRType::Float,
                        // Iterating a list of instances keeps the element's
                        // class, so `for it in items: it.field` resolves the
                        // field instead of reading 0 off an untyped pointer.
                        class @ IRType::Class(_) => class,
                        // An optional instance is one word too, its pointer
                        // or 0 (`gather(..., return_exceptions=True)`'s).
                        IRType::Optional(inner) if matches!(*inner, IRType::Class(_)) => {
                            IRType::Optional(inner)
                        }
                        // A JavaScript value: a proxy's block.
                        IRType::JsProxy => IRType::JsProxy,
                        // A str element, so what the body computes from it
                        // (`line.strip()`) is typed for the scan too; code
                        // generation would make it a str in any case.
                        text @ (IRType::String | IRType::Bytes) => text,
                        _ => IRType::Unknown,
                    };
                    let target_ty_for_companion = target_ty.clone();
                    ctx.add_local(target, target_ty);
                    // A string element binds as an (offset, length) pair, the
                    // same as an assignment target, so it needs the companion
                    // length local. Without it a read of the loop variable
                    // pushed one word where the rest of codegen expects two,
                    // and using it as a dict key dropped the offset instead of
                    // the length. The element type is not known until codegen,
                    // so the companion is reserved for every non-float target.
                    if !matches!(target_ty_for_companion, IRType::Float) {
                        ctx.add_local(&strlen_local_name(target), IRType::Int);
                    }
                }
                // Reserve this loop's iterator helper locals up front (codegen
                // can't add locals after the function's local vector is fixed).
                // Keyed by sequence number so nested loops get distinct locals.
                let seq = ctx.for_loop_seq;
                ctx.for_loop_seq += 1;
                ctx.add_local(&format!("__iter_ptr_{seq}"), IRType::Unknown);
                ctx.add_local(&format!("__iter_idx_{seq}"), IRType::Int);
                ctx.add_local(&format!("__iter_len_{seq}"), IRType::Int);
                // The key a dict walk last bound, to tell when the dict's keys
                // changed under the loop: its word (a root, since it may be a
                // str), and a float key's high word.
                ctx.add_local(&format!("__iter_key_{seq}"), IRType::Unknown);
                ctx.add_local(&format!("__iter_khi_{seq}"), IRType::Int);
                scan_and_allocate_locals(body, ctx);
                if let Some(else_body) = else_body {
                    scan_and_allocate_locals(else_body, ctx);
                }
            }
            IRStatement::Raise { .. } => {
                // Raise uses the shared exception-state locals; reserve them so
                // codegen never has to add locals after the local set is fixed.
                ensure_local(ctx, "__exception_flag", IRType::Int);
                ensure_local(ctx, "__exception_type", IRType::Int);
            }
            IRStatement::TryExcept {
                try_body,
                except_handlers,
                finally_body,
            } => {
                ensure_local(ctx, "__exception_flag", IRType::Int);
                ensure_local(ctx, "__exception_type", IRType::Int);
                scan_and_allocate_locals(try_body, ctx);

                for handler in except_handlers {
                    // The `as` name holds the exception object, typed as the
                    // class the handler names (their common base for several),
                    // in a local of the handler's own: CPython unbinds the name
                    // when the handler ends, so each handler's binding is
                    // separate, and `except NotFound as e` in one handler keeps
                    // its fields beside `except ValueError as e` in another.
                    let alias = handler.name.as_ref().map(|name| {
                        let class = handler_class(ctx, &handler.exception_types)
                            .unwrap_or_else(|| "BaseException".to_string());
                        let local = handler_alias(ctx);
                        ensure_local(ctx, &local, IRType::Class(class));
                        bind_alias(ctx, name, &local)
                    });
                    ensure_local(ctx, &caught_code_local(ctx.except_scan_depth), IRType::Int);
                    // The exception object, which only this local holds once
                    // the handler has taken it: typed as a reference so the
                    // collector sees it.
                    ensure_local(
                        ctx,
                        &caught_value_local(ctx.except_scan_depth),
                        IRType::Unknown,
                    );
                    ctx.except_scan_depth += 1;
                    scan_and_allocate_locals(&handler.body, ctx);
                    ctx.except_scan_depth -= 1;
                    if let (Some(name), Some(saved)) = (&handler.name, alias) {
                        unbind_alias(ctx, name, saved);
                    }
                }

                if let Some(finally_body) = finally_body {
                    // Where the exception in flight waits while `finally`
                    // runs: its class id, and the object, typed as a
                    // reference so the collector sees it.
                    let (code, value) = finally_locals(ctx);
                    ensure_local(ctx, &code, IRType::Int);
                    ensure_local(ctx, &value, IRType::Unknown);
                    scan_and_allocate_locals(finally_body, ctx);
                }
            }
            // Storing an instance into a collection local widens its element
            // class the way reassigning a local does.
            IRStatement::Expression(IRExpr::MethodCall {
                object,
                method_name,
                arguments,
            }) if matches!(method_name.as_str(), "append" | "insert" | "add") => {
                if let (IRExpr::Variable(name), Some(value)) = (object.as_ref(), arguments.last()) {
                    let assigned = infer_value_type(value, ctx);
                    adopt_element(name, None, &scanned_type(value, assigned.clone(), ctx), ctx);
                    widen_class_element(name, &assigned, ctx);
                }
            }
            IRStatement::IndexAssign {
                container: IRExpr::Variable(name),
                index,
                value,
            } => {
                let assigned = infer_value_type(value, ctx);
                let key = scanned_type(index, infer_value_type(index, ctx), ctx);
                adopt_element(
                    name,
                    Some(&key),
                    &scanned_type(value, assigned.clone(), ctx),
                    ctx,
                );
                widen_class_element(name, &assigned, ctx);
            }
            // No `IRStatement::With` arm: `ir::context_managers` rewrites every
            // `with` into `__enter__`/`__exit__` calls over ordinary
            // assignments before the compiler sees the body.
            _ => {}
        }
    }
}

/// Compile a function body into WebAssembly instructions
pub fn compile_body(
    body: &IRBody,
    func: &mut Function,
    ctx: &mut CompilationContext,
    memory_layout: &MemoryLayout,
) {
    for stmt in &body.statements {
        let calls = func.runtime_calls();
        let outer_dropped = ctx.dropped_finalizable.replace(false);
        let outer_touched = ctx.touched_finalizable.replace(false);
        compile_statement(stmt, func, ctx, memory_layout);
        let touched = ctx.touched_finalizable.replace(outer_touched);
        let dropped = ctx.dropped_finalizable.replace(outer_dropped);
        // A statement that stores may have overwritten the last reference
        // to whatever it handled.
        let dropped = dropped || (touched && stores(stmt));
        if dropped {
            ctx.function_drops.set(true);
        }
        end_statement(func, ctx, calls, dropped);
    }
}

/// Whether a statement can overwrite or remove a reference: an assignment
/// of any kind, or a call of a method that takes something out of a
/// collection.
fn stores(stmt: &IRStatement) -> bool {
    match stmt {
        IRStatement::Assign { .. }
        | IRStatement::AttributeAssign { .. }
        | IRStatement::IndexAssign { .. }
        | IRStatement::TupleUnpack { .. }
        | IRStatement::AugAssign { .. }
        | IRStatement::AttributeAugAssign { .. } => true,
        IRStatement::Expression(IRExpr::MethodCall { method_name, .. }) => matches!(
            method_name.as_str(),
            "pop"
                | "popitem"
                | "popleft"
                | "clear"
                | "remove"
                | "discard"
                | "update"
                | "difference_update"
                | "intersection_update"
                | "symmetric_difference_update"
                | crate::ir::DEL_ITEM_METHOD
                | crate::ir::DEL_SLICE_METHOD
        ),
        _ => false,
    }
}

/// What follows a statement's code: the temporaries it left on the root
/// stack are dropped, which is safe because no expression of this function
/// is being evaluated any more, and a collection runs if one is due.
///
/// `calls` is the count of runtime calls before the statement. One that made
/// none allocated nothing and read nothing out of the heap, so it has nothing
/// to drop. `dropped` says the statement may have let go of the last
/// reference to an object with a finalizer, which is then run now, as
/// CPython runs it.
pub(crate) fn end_statement(
    func: &mut Function,
    ctx: &CompilationContext,
    calls: u32,
    dropped: bool,
) {
    use crate::compiler::gc::{
        GcFn, COLLECT_DROPPED, FIN_LIVE_GLOBAL, GC_PENDING_GLOBAL, RS_TOP_GLOBAL,
    };
    use crate::compiler::runtime::Helper;
    let called = func.runtime_calls() > calls;
    if dropped && !ctx.finalizer_reach.is_empty() {
        // The frame's locals are used whether or not anything was called.
        func.note_root_use();
        let collect = ctx.helper(Helper::Gc(GcFn::Collect));
        func.instruction(&Instruction::GlobalGet(RS_TOP_GLOBAL));
        func.instruction(&Instruction::LocalSet(ctx.rs_spare_local));
        crate::compiler::emit::emit_drop_temporaries(func, ctx.rs_temps_local);
        func.instruction(&Instruction::GlobalGet(FIN_LIVE_GLOBAL));
        func.instruction(&Instruction::If(BlockType::Empty));
        func.instruction(&Instruction::LocalGet(ctx.rs_temps_local));
        func.instruction(&Instruction::LocalGet(ctx.rs_spare_local));
        func.instruction(&Instruction::I32Const(COLLECT_DROPPED));
        func.instruction(&Instruction::I32Const(0));
        func.instruction(&Instruction::Call(collect));
        func.instruction(&Instruction::End);
    } else if called {
        crate::compiler::emit::emit_drop_temporaries(func, ctx.rs_temps_local);
    }
    if called {
        let safepoint = ctx.helper(Helper::Gc(GcFn::Safepoint));
        func.instruction(&Instruction::GlobalGet(GC_PENDING_GLOBAL));
        func.instruction(&Instruction::If(BlockType::Empty));
        func.instruction(&Instruction::Call(safepoint));
        func.instruction(&Instruction::End);
    }
}

fn compile_statement(
    stmt: &IRStatement,
    func: &mut Function,
    ctx: &mut CompilationContext,
    memory_layout: &MemoryLayout,
) {
    {
        // `c[k] = v` and `a += b` on an instance call its special methods.
        let rewritten = crate::compiler::dunders::rewrite_statement(stmt, ctx);
        let stmt = rewritten.as_ref().unwrap_or(stmt);
        match stmt {
            IRStatement::Return(expr_opt) => {
                if ctx.return_self {
                    // Inside `__init__` every return yields `self` (local 0) so
                    // the instantiation site receives the instance pointer.
                    // Python only allows `return` / `return None` here; any
                    // expression is still evaluated for effect, then discarded.
                    if let Some(expr) = expr_opt {
                        let ty = emit_expr(expr, func, ctx, memory_layout, None);
                        match ty {
                            IRType::None => {}
                            IRType::String | IRType::Bytes => {
                                func.instruction(&Instruction::Drop);
                                func.instruction(&Instruction::Drop);
                            }
                            _ => {
                                func.instruction(&Instruction::Drop);
                            }
                        }
                    }
                    func.instruction(&Instruction::LocalGet(0));
                } else if let Some(expr) = expr_opt {
                    // The declared return type is the expected type, so a value
                    // of the other numeric width is converted rather than
                    // returned as-is. `return 10 / n` from a function declared
                    // `-> int` is the case that matters: true division makes
                    // that an f64, and an f64 in an i32 result does not
                    // validate.
                    let ret_ty = ctx.current_return_type.clone();
                    let ty = crate::compiler::expression::emit_value(
                        expr,
                        func,
                        ctx,
                        memory_layout,
                        Some(&ret_ty),
                    );
                    ctx.check_class_store(&ty, &ret_ty, "a return value");
                    ctx.check_untyped_store(&ty, &ret_ty, "a return value");
                    // A number declared, something else returned (or the other
                    // way): the caller would read one as the other. Python
                    // returns the value whatever the annotation says.
                    let number =
                        |t: &IRType| matches!(t, IRType::Int | IRType::Bool | IRType::Float);
                    let text = |t: &IRType| matches!(t, IRType::String | IRType::Bytes);
                    let heap = |t: &IRType| {
                        text(t)
                            || matches!(
                                t,
                                IRType::List(_)
                                    | IRType::Dict(..)
                                    | IRType::Set(_)
                                    | IRType::Tuple(_)
                                    | IRType::VarTuple(_)
                                    | IRType::Class(_)
                            )
                    };
                    if (number(&ret_ty) && heap(&ty))
                        || (text(&ret_ty) && (number(&ty) || (text(&ty) && ty != ret_ty)))
                    {
                        ctx.report(format!(
                            "a '{}' is returned from a function declared to return '{}', which \
                             its callers would read as the declared type; Python returns the \
                             '{}'. Hint: correct the annotation",
                            crate::type_to_string(&ty),
                            crate::type_to_string(&ret_ty),
                            crate::type_to_string(&ty)
                        ));
                    }
                    match (&ret_ty, &ty) {
                        // `return 10 / n` from `-> int`: Python returns the
                        // float whatever the annotation says.
                        (IRType::Int | IRType::Bool, IRType::Float) => {
                            ctx.report(
                                "a float is returned from a function declared to return an int, \
                                 which would truncate it; Python returns the float. Hint: \
                                 declare '-> float', or use '//' or int()",
                            );
                            func.instruction(&Instruction::I32TruncF64S);
                        }
                        (IRType::Float, IRType::Int | IRType::Bool) => {
                            func.instruction(&Instruction::F64ConvertI32S);
                        }
                        // A string/bytes value is an (offset, length) pair, but
                        // a function returns a single word. Drop the length (on
                        // top) and return the offset; the length-prefixed blob
                        // lets a caller recover the length via
                        // `load(offset - 4)`.
                        (_, IRType::String | IRType::Bytes) => {
                            func.instruction(&Instruction::Drop);
                        }
                        _ => {}
                    }
                } else {
                    func.instruction(&Instruction::I32Const(0));
                }
                func.instruction(&Instruction::Return);
            }
            IRStatement::Assign {
                target,
                value,
                var_type,
            } if assigns_module_global(ctx, target) => {
                // A module definition evaluated once, or rebound by a function
                // that declares it `global`: store it in its global. The
                // definition records the type every reader will see, and a
                // rebinding has to keep it.
                let global = ctx.module_global_index[target];
                // A start with statements can assign a global again, which
                // keeps the type it was first given, as a function's
                // rebinding does.
                let recorded = if ctx.in_module_init && !ctx.start_runs {
                    None
                } else {
                    ctx.module_global_types.get(target).cloned()
                };
                // A type the scan only partly knew (a list of what it could
                // not tell) is not what the value is built as.
                let expected = recorded
                    .as_ref()
                    .filter(|t| !(ctx.in_module_init && has_unknown(t)))
                    .or(var_type.as_ref());
                let emitted = crate::compiler::expression::emit_value(
                    value,
                    func,
                    ctx,
                    memory_layout,
                    expected,
                );
                if matches!(recorded, Some(IRType::Float))
                    && matches!(emitted, IRType::Int | IRType::Bool)
                {
                    func.instruction(&Instruction::F64ConvertI32S);
                }
                let ty = match (&recorded, var_type) {
                    (Some(recorded), _) => {
                        ctx.check_class_store(&emitted, recorded, &format!("global '{target}'"));
                        let fits = recorded == &emitted
                            || matches!(
                                (recorded, &emitted),
                                (IRType::Float, IRType::Int | IRType::Bool)
                                    | (_, IRType::Class(_))
                                    | (IRType::List(_), IRType::List(_))
                                    | (IRType::VarTuple(_), IRType::VarTuple(_))
                                    | (IRType::Dict(..), IRType::Dict(..))
                                    | (IRType::Set(_), IRType::Set(_))
                            );
                        if !fits {
                            ctx.report(format!(
                                "the global '{target}' is typed '{}' and cannot be rebound to a '{}'",
                                crate::type_to_string(recorded),
                                crate::type_to_string(&emitted)
                            ));
                        }
                        // What the scan recorded may not know the elements yet.
                        if fits && has_unknown(recorded) && !has_unknown(&emitted) {
                            emitted.clone()
                        } else {
                            recorded.clone()
                        }
                    }
                    (None, Some(declared)) if !matches!(declared, IRType::Unknown) => {
                        declared.clone()
                    }
                    (None, _) => emitted.clone(),
                };
                if matches!(emitted, IRType::String | IRType::Bytes) {
                    func.instruction(&Instruction::Drop); // the length; the offset carries it
                }
                if matches!(ty, IRType::Float) != matches!(emitted, IRType::Float) {
                    ctx.report(format!(
                        "module-level '{target}' is declared {} but its value is a {}",
                        crate::type_to_string(&ty),
                        crate::type_to_string(&emitted)
                    ));
                }
                func.instruction(&Instruction::GlobalSet(global));
                ctx.note_drop(&ty);
                if ctx.in_module_init {
                    ctx.module_global_types.insert(target.clone(), ty);
                }
            }
            IRStatement::Assign {
                target,
                value,
                var_type,
            } => {
                // Get the expected type for the assignment
                let expected_type = var_type
                    .as_ref()
                    .cloned()
                    .or_else(|| ctx.get_local_info(target).map(|info| info.var_type.clone()));

                // Emit code for the value
                let value_type = crate::compiler::expression::emit_value(
                    value,
                    func,
                    ctx,
                    memory_layout,
                    expected_type.as_ref(),
                );
                if let Some(expected) = &expected_type {
                    ctx.check_class_store(
                        &value_type,
                        expected,
                        &format!("assigning to '{target}'"),
                    );
                    // A local holds one kind of scalar for the whole function,
                    // so `x = 5` then `x = "a"` would read the string's offset
                    // as the int.
                    crate::compiler::expression::check_scalar_store(
                        ctx,
                        &value_type,
                        expected,
                        &format!("the value assigned to '{target}'"),
                    );
                }

                // An unannotated local is allocated as Unknown (an i32 slot).
                // Recover the element/entry types of collections so later
                // indexing knows how to load each slot. Only types that live in
                // that same i32 slot are adopted, so the already-fixed local
                // layout is undisturbed: every pointer-shaped type, plus `int`
                // and `bool`. (`float` is an f64 slot and cannot be adopted
                // here.) A local the scan could only type as a collection of
                // Unknown (e.g. a comprehension result, whose element type is
                // resolved during codegen) is upgraded the same way once the
                // emitted value reports the concrete element type.
                //
                // Adopting `int` is what lets a value that passes through a
                // local keep its type: `n = 3` followed by `xs.append(n)` into a
                // float collection used to reach the write path as Unknown,
                // which is one word wide, and stored 4 bytes into an 8-byte slot
                // (#123). It is an int there, which the write refuses.
                if let Some(info) = ctx.locals_map.get_mut(target) {
                    let adopt = match (&info.var_type, &value_type) {
                        (IRType::Unknown, _) => matches!(
                            value_type,
                            IRType::List(_)
                                | IRType::Tuple(_)
                                | IRType::VarTuple(_)
                                | IRType::Dict(_, _)
                                | IRType::Set(_)
                                | IRType::String
                                | IRType::Bytes
                                | IRType::Class(_)
                                | IRType::Int
                                | IRType::Bool
                                | IRType::Range
                                | IRType::Callable { .. }
                        ),
                        (IRType::List(elem), IRType::List(_))
                        | (IRType::Set(elem), IRType::Set(_))
                            if **elem == IRType::Unknown =>
                        {
                            true
                        }
                        (IRType::Dict(key, val), IRType::Dict(_, _))
                            if **key == IRType::Unknown && **val == IRType::Unknown =>
                        {
                            true
                        }
                        // The scan typed what it could see; the emitted value
                        // fills in members it could not (an int inside a tuple
                        // literal, which it leaves unknown). The local's own
                        // width is a pointer either way.
                        (held, emitted) => refines(held, emitted),
                    };
                    if adopt {
                        info.var_type = value_type.clone();
                    }
                }

                if let Some(info) = ctx.get_local_info(target) {
                    ctx.note_drop(&info.var_type);
                }
                if let Some(local_idx) = ctx.get_local_index(target) {
                    // Whatever the scan typed the local as, it holds a
                    // reference now, which the collector has to see.
                    if crate::compiler::expression::is_reference(&value_type) {
                        func.make_eligible(local_idx);
                    }
                    // A string/bytes value is an (offset, length) pair with the
                    // length on top of the stack. Store the length into the
                    // companion local first, then the offset into the named one.
                    if matches!(value_type, IRType::String | IRType::Bytes) {
                        match ctx.get_local_index(&strlen_local_name(target)) {
                            Some(len_idx) => func.instruction(&Instruction::LocalSet(len_idx)),
                            // No companion was reserved (inference missed this
                            // string local); drop the length to keep the stack
                            // balanced rather than leaving it stranded.
                            None => func.instruction(&Instruction::Drop),
                        };
                    }
                    // A number into one of the program's own variables. A
                    // name the compiler made is left to the general rule: a
                    // closure's cell is typed as an int and is an address.
                    if matches!(value_type, IRType::Int | IRType::Bool) && !target.starts_with("__")
                    {
                        func.set_number_local(local_idx);
                    } else {
                        func.instruction(&Instruction::LocalSet(local_idx));
                    }
                } else {
                    // No variable was reserved for the name: report it rather
                    // than stop the compiler, keeping the stack balanced.
                    ctx.report(format!(
                        "'{target}' is assigned where no variable was reserved for it"
                    ));
                    func.instruction(&Instruction::Drop);
                    if matches!(value_type, IRType::String | IRType::Bytes) {
                        func.instruction(&Instruction::Drop);
                    }
                }
            }
            IRStatement::TupleUnpack {
                targets,
                value,
                starred,
            } => {
                // A str or bytes unpacks as its characters or byte values
                // (`head, *tail = "abc"`), the list `unpack_listed` builds; the
                // pair it is was walked as a collection pointer, and the module
                // failed to validate.
                let listed = unpack_listed(value, ctx);
                let value = listed.as_ref().unwrap_or(value);
                // Emit code for the value (a tuple or list pointer; both share
                // the [len:i32][slot0][slot1]... layout)
                let value_type = emit_expr(value, func, ctx, memory_layout, None);
                if matches!(value_type, IRType::String | IRType::Bytes) {
                    ctx.report(
                        "unpacking a str or bytes value whose type is not known before it is \
                         computed is not supported. Hint: assign it to an annotated variable \
                         first",
                    );
                    func.instruction(&Instruction::Drop);
                    func.instruction(&Instruction::Drop);
                    return;
                }

                // What each target holds, now that the value's type is known
                // exactly. An untyped target adopts an i32-slot member type
                // (the local's width is fixed, and every such type shares it);
                // a float member needs the f64 local the scan should have
                // allocated, and is refused rather than truncated into an i32.
                let mut target_types = Vec::with_capacity(targets.len());
                for (i, target) in targets.iter().enumerate() {
                    if Some(i) == *starred {
                        target_types.push(IRType::Unknown);
                        continue;
                    }
                    let member = unpack_member_type(&value_type, i, targets.len(), *starred);
                    let local_ty = ctx
                        .get_local_info(target)
                        .map(|info| info.var_type.clone())
                        .unwrap_or(IRType::Unknown);
                    if matches!(member, IRType::Float) && !matches!(local_ty, IRType::Float) {
                        ctx.report(format!(
                            "unpacking a float into '{target}', which holds a {} here. \
                             Hint: annotate the value being unpacked, or the variable",
                            crate::type_to_string(&local_ty)
                        ));
                    }
                    if matches!(local_ty, IRType::Unknown) && !matches!(member, IRType::Float) {
                        if let Some(info) = ctx.locals_map.get_mut(target) {
                            info.var_type = member.clone();
                        }
                    }
                    target_types.push(
                        ctx.get_local_info(target)
                            .map(|info| info.var_type.clone())
                            .unwrap_or(IRType::Unknown),
                    );
                }

                // Keep the pointer, then load the element count
                func.instruction(&Instruction::LocalSet(ctx.temp_local));
                func.instruction(&Instruction::LocalGet(ctx.temp_local));
                func.instruction(&Instruction::I32Load(MemArg {
                    offset: 0,
                    align: 2,
                    memory_index: 0,
                }));

                // Bind a target variable from the value on the stack. A str
                // or bytes target's companion local holds its length, which a
                // read of the variable takes from there: it is set from the
                // blob's prefix, or the variable read on as its old length
                // (`best, n = key, 1` after `best = ""` read as empty).
                let set_target = |func: &mut Function, ctx: &CompilationContext, target: &str| {
                    if let Some(local_idx) = ctx.get_local_index(target) {
                        let text = ctx.get_local_info(target).is_some_and(|info| {
                            matches!(info.var_type, IRType::String | IRType::Bytes)
                        });
                        match ctx.get_local_index(&strlen_local_name(target)) {
                            Some(len_idx) if text => {
                                func.instruction(&Instruction::LocalTee(local_idx));
                                func.instruction(&Instruction::I32Const(
                                    crate::ir::STRING_LEN_PREFIX as i32,
                                ));
                                func.instruction(&Instruction::I32Sub);
                                func.instruction(&Instruction::I32Load(MemArg {
                                    offset: 0,
                                    align: 2,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::LocalSet(len_idx));
                            }
                            _ => {
                                func.instruction(&Instruction::LocalSet(local_idx));
                            }
                        }
                    } else {
                        ctx.report(format!(
                            "'{target}' is assigned where no variable was reserved for it"
                        ));
                        func.instruction(&Instruction::Drop);
                    }
                };

                if let Some(star) = starred {
                    // Extended unpacking `a, *b, c = xs`: the scalars bind
                    // positionally from the front and back, and the starred
                    // target collects the middle as a fresh runtime list.
                    let before = *star;
                    let after = targets.len() - 1 - before;
                    let n = ctx.temp_local + 1;
                    let mid_len = ctx.temp_local + 2;
                    let mid_ptr = ctx.temp_local + 3;
                    func.instruction(&Instruction::LocalSet(n));

                    // Too few values for the targets around the star is a
                    // ValueError in Python; the targets used to read past the end.
                    func.instruction(&Instruction::LocalGet(n));
                    func.instruction(&Instruction::I32Const((before + after) as i32));
                    func.instruction(&Instruction::I32LtS);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    let prefix = format!(
                        "not enough values to unpack (expected at least {}, got ",
                        before + after
                    );
                    emit_raise(
                        func,
                        ctx,
                        "ValueError",
                        crate::compiler::exceptions::ExcArg::Count(&prefix, n, ")"),
                        1,
                    );
                    func.instruction(&Instruction::End);

                    // Front targets: element i at HEADER + i*SLOT. (Float
                    // members still bind as their i32 low word — the existing
                    // tuple-unpack limitation.)
                    for (i, target) in targets[..before].iter().enumerate() {
                        func.instruction(&Instruction::LocalGet(ctx.temp_local));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: COLLECTION_DATA as u64,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: ((i as u32) * COLLECTION_SLOT) as u64,
                            align: 2,
                            memory_index: 0,
                        }));
                        set_target(func, ctx, target);
                    }

                    // mid_len = max(n - before - after, 0); the clamp keeps a
                    // too-short value (a runtime ValueError in Python) from
                    // trapping on a negative-size allocation.
                    func.instruction(&Instruction::LocalGet(n));
                    func.instruction(&Instruction::I32Const((before + after) as i32));
                    func.instruction(&Instruction::I32Sub);
                    func.instruction(&Instruction::LocalTee(mid_len));
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::LocalGet(mid_len));
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::I32GtS);
                    func.instruction(&Instruction::Select);
                    func.instruction(&Instruction::LocalSet(mid_len));

                    // mid_ptr = __alloc(HEADER + mid_len*SLOT), header = mid_len
                    func.instruction(&Instruction::LocalGet(mid_len));
                    func.instruction(&Instruction::I32Const(COLLECTION_SLOT as i32));
                    func.instruction(&Instruction::I32Mul);
                    func.instruction(&Instruction::I32Const(COLLECTION_HEADER as i32));
                    func.instruction(&Instruction::I32Add);
                    func.instruction(&Instruction::Call(ctx.alloc_fn()));
                    func.instruction(&Instruction::LocalSet(mid_ptr));
                    func.instruction(&Instruction::LocalGet(mid_ptr));
                    func.instruction(&Instruction::LocalGet(mid_len));
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset: 0,
                        align: 2,
                        memory_index: 0,
                    }));
                    // The slice block is sized exactly for its elements, so its
                    // capacity equals its length.
                    func.instruction(&Instruction::LocalGet(mid_ptr));
                    func.instruction(&Instruction::LocalGet(mid_len));
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset: COLLECTION_CAP as u64,
                        align: 2,
                        memory_index: 0,
                    }));
                    // Its elements start immediately after its own header.
                    func.instruction(&Instruction::LocalGet(mid_ptr));
                    func.instruction(&Instruction::LocalGet(mid_ptr));
                    func.instruction(&Instruction::I32Const(COLLECTION_HEADER as i32));
                    func.instruction(&Instruction::I32Add);
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset: COLLECTION_DATA as u64,
                        align: 2,
                        memory_index: 0,
                    }));

                    // Slots are contiguous, so the middle slice is one
                    // memory.copy from source slot `before`.
                    func.instruction(&Instruction::LocalGet(mid_ptr));
                    func.instruction(&Instruction::I32Const(COLLECTION_HEADER as i32));
                    func.instruction(&Instruction::I32Add);
                    func.instruction(&Instruction::LocalGet(ctx.temp_local));
                    func.instruction(&Instruction::I32Load(MemArg {
                        offset: COLLECTION_DATA as u64,
                        align: 2,
                        memory_index: 0,
                    }));
                    func.instruction(&Instruction::I32Const(
                        (before as u32 * COLLECTION_SLOT) as i32,
                    ));
                    func.instruction(&Instruction::I32Add);
                    func.instruction(&Instruction::LocalGet(mid_len));
                    func.instruction(&Instruction::I32Const(COLLECTION_SLOT as i32));
                    func.instruction(&Instruction::I32Mul);
                    func.instruction(&Instruction::MemoryCopy {
                        src_mem: 0,
                        dst_mem: 0,
                    });

                    func.instruction(&Instruction::LocalGet(mid_ptr));
                    set_target(func, ctx, &targets[before]);

                    // Back targets: element (n - after + k) for the k-th
                    // target after the star; the index is runtime because n is.
                    for (k, target) in targets[before + 1..].iter().enumerate() {
                        func.instruction(&Instruction::LocalGet(n));
                        func.instruction(&Instruction::I32Const(k as i32 - after as i32));
                        func.instruction(&Instruction::I32Add);
                        func.instruction(&Instruction::I32Const(COLLECTION_SLOT as i32));
                        func.instruction(&Instruction::I32Mul);
                        func.instruction(&Instruction::LocalGet(ctx.temp_local));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: COLLECTION_DATA as u64,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::I32Add);
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                        set_target(func, ctx, target);
                    }
                } else {
                    // A value of the wrong length is a ValueError ("too many" or
                    // "not enough values to unpack"). It was ignored, so the
                    // targets read past the end or silently dropped the rest.
                    let n = ctx.temp_local + 1;
                    func.instruction(&Instruction::LocalTee(n));
                    func.instruction(&Instruction::I32Const(targets.len() as i32));
                    func.instruction(&Instruction::I32Ne);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    func.instruction(&Instruction::LocalGet(n));
                    func.instruction(&Instruction::I32Const(targets.len() as i32));
                    func.instruction(&Instruction::I32GtS);
                    func.instruction(&Instruction::If(BlockType::Empty));
                    let many = format!("too many values to unpack (expected {})", targets.len());
                    emit_raise(
                        func,
                        ctx,
                        "ValueError",
                        crate::compiler::exceptions::ExcArg::Text(&many),
                        2,
                    );
                    func.instruction(&Instruction::End);
                    let few = format!(
                        "not enough values to unpack (expected {}, got ",
                        targets.len()
                    );
                    emit_raise(
                        func,
                        ctx,
                        "ValueError",
                        crate::compiler::exceptions::ExcArg::Count(&few, n, ")"),
                        1,
                    );
                    func.instruction(&Instruction::End);

                    // Extract each element from the tuple and assign to target
                    // variables. Element i sits at HEADER + i*SLOT. A float target
                    // would need an f64 load here; tuple-unpack targets are not yet
                    // type-inferred, so float members still bind as their i32 low
                    // word (a documented follow-up, mirroring the loop-var case).
                    for (i, target) in targets.iter().enumerate() {
                        // Load the element block, then the slot inside it.
                        func.instruction(&Instruction::LocalGet(ctx.temp_local));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: COLLECTION_DATA as u64,
                            align: 2,
                            memory_index: 0,
                        }));

                        // Add offset to get element (i*SLOT)
                        func.instruction(&Instruction::I32Const(
                            ((i as u32) * COLLECTION_SLOT) as i32,
                        ));
                        func.instruction(&Instruction::I32Add);

                        // Load the element at the target's width: a float
                        // member is a whole f64 slot, anything else its word.
                        let member = unpack_member_type(&value_type, i, targets.len(), None);
                        let target_is_float = matches!(target_types[i], IRType::Float);
                        if target_is_float && matches!(member, IRType::Float) {
                            func.instruction(&Instruction::F64Load(MemArg {
                                offset: 0,
                                align: 2,
                                memory_index: 0,
                            }));
                        } else {
                            func.instruction(&Instruction::I32Load(MemArg {
                                offset: 0,
                                align: 2,
                                memory_index: 0,
                            }));
                            if target_is_float {
                                func.instruction(&Instruction::F64ConvertI32S);
                            }
                        }

                        // Store in target variable
                        set_target(func, ctx, target);
                    }
                }
            }
            IRStatement::If {
                condition,
                then_body,
                else_body,
            } => {
                // Emit the condition and reduce it to Python's truth value:
                // a str is an (offset, length) pair and a collection is a
                // pointer, neither of which is a bool on its own.
                let cond_ty = crate::compiler::expression::emit_condition(
                    condition,
                    func,
                    ctx,
                    memory_layout,
                );
                crate::compiler::expression::emit_truthiness(func, ctx, &cond_ty);

                // If-else block with no result value
                func.instruction(&Instruction::If(BlockType::Empty));

                // The `if`/`else` frame wraps both branches, so a break/continue
                // nested here is one level deeper than the surrounding loop body.
                ctx.block_depth += 1;

                // branch
                compile_body(then_body, func, ctx, memory_layout);

                if let Some(else_body) = else_body {
                    func.instruction(&Instruction::Else);
                    // branch
                    compile_body(else_body, func, ctx, memory_layout);
                }

                ctx.block_depth -= 1;
                func.instruction(&Instruction::End);
            }

            IRStatement::Raise { exception, cause } => {
                // `raise StopIteration` signals iterator exhaustion across the
                // call boundary: set the module-wide stop flag (global 1) and
                // return this function's default value. The caller's drive
                // loop reads the flag through the `__waspy_stop_check`
                // intrinsic and breaks.
                let raised_name = match exception {
                    Some(IRExpr::FunctionCall { function_name, .. }) => {
                        Some(function_name.as_str())
                    }
                    Some(IRExpr::Variable(name)) | Some(IRExpr::Param(name)) => Some(name.as_str()),
                    _ => None,
                };
                if raised_name == Some("StopIteration") {
                    func.instruction(&Instruction::I32Const(1));
                    func.instruction(&Instruction::GlobalSet(1));
                    match ctx.current_return_type {
                        IRType::Float => {
                            func.instruction(&Instruction::F64Const(0.0_f64.into()));
                        }
                        // A caller reads a string's length ahead of its
                        // offset, so the default is a real (empty) string.
                        IRType::String | IRType::Bytes => {
                            let empty = memory_layout.string_offsets.get("").copied().unwrap_or(0);
                            func.instruction(&Instruction::I32Const(empty as i32));
                        }
                        _ => {
                            func.instruction(&Instruction::I32Const(0));
                        }
                    }
                    func.instruction(&Instruction::Return);
                    return;
                }

                // A bare `raise` raises again what the innermost handler
                // caught; anything else raises an exception object: a class
                // named alone is instantiated with no arguments, and an
                // instance (constructed here, or one a handler caught) is
                // raised as it is.
                let Some(exc_expr) = exception else {
                    match ctx.reraise_codes.last().map(|(_, c, v)| (*c, *v)) {
                        Some((code_local, value_local)) => {
                            func.instruction(&Instruction::LocalGet(code_local));
                            func.instruction(&Instruction::GlobalSet(EXC_TYPE_GLOBAL));
                            func.instruction(&Instruction::LocalGet(value_local));
                            func.instruction(&Instruction::GlobalSet(EXC_VALUE_GLOBAL));
                            emit_exception_transfer(func, ctx, 0);
                        }
                        None => crate::compiler::exceptions::emit_raise_builtin(
                            func,
                            ctx,
                            "RuntimeError",
                            crate::compiler::exceptions::ExcArg::Text(
                                "No active exception to reraise",
                            ),
                            0,
                        ),
                    }
                    return;
                };
                let emit_exception =
                    |expr: &IRExpr, func: &mut Function, ctx: &mut CompilationContext| {
                        let expr = match expr {
                            IRExpr::Variable(name)
                                if ctx.get_local_info(name).is_none()
                                    && crate::compiler::exceptions::is_exception_class(
                                        ctx, name,
                                    ) =>
                            {
                                IRExpr::FunctionCall {
                                    function_name: name.clone(),
                                    arguments: Vec::new(),
                                }
                            }
                            other => other.clone(),
                        };
                        let ty = emit_expr(&expr, func, ctx, memory_layout, None);
                        match &ty {
                            IRType::Class(c)
                                if crate::compiler::exceptions::is_exception_class(ctx, c) => {}
                            other => {
                                ctx.report(format!(
                                    "raise raises TypeError: exceptions must derive from \
                                 BaseException, not {}",
                                    crate::compiler::operators::python_type_name(other)
                                ));
                                for _ in 0..(1 + matches!(other, IRType::String | IRType::Bytes)
                                    as usize)
                                {
                                    func.instruction(&Instruction::Drop);
                                }
                                func.instruction(&Instruction::I32Const(0));
                            }
                        }
                    };
                emit_exception(exc_expr, func, ctx);
                let Some(obj) = ctx.hold() else {
                    ctx.report("a raise is nested too deep to compile");
                    func.instruction(&Instruction::Drop);
                    return;
                };
                func.instruction(&Instruction::LocalSet(obj));
                // `raise X from Y`: Y (or None) is X's `__cause__`.
                if let Some(cause) = cause {
                    if matches!(cause, IRExpr::Const(crate::ir::IRConstant::None)) {
                        func.instruction(&Instruction::I32Const(0));
                    } else {
                        emit_exception(cause, func, ctx);
                    }
                    func.instruction(&Instruction::LocalSet(ctx.temp_local));
                    let offset = ctx
                        .get_class_info("BaseException")
                        .and_then(|c| c.field_offsets.get("__cause__").copied())
                        .unwrap_or(0);
                    func.instruction(&Instruction::LocalGet(obj));
                    func.instruction(&Instruction::LocalGet(ctx.temp_local));
                    func.instruction(&Instruction::I32Store(MemArg {
                        offset,
                        align: 2,
                        memory_index: 0,
                    }));
                }
                ctx.release_held();
                crate::compiler::exceptions::emit_raise_object(func, ctx, obj, 0);
            }

            IRStatement::While { condition, body } => {
                // Outer block: `break` branches here to exit the loop.
                func.instruction(&Instruction::Block(BlockType::Empty));
                ctx.block_depth += 1;
                let break_level = ctx.block_depth;

                func.instruction(&Instruction::Loop(BlockType::Empty));
                ctx.block_depth += 1;

                // Condition check: exit the loop when the condition is false.
                // Emitted before the inner continue block so this `BrIf(1)` still
                // targets the outer break block from inside the loop.
                let calls = func.runtime_calls();
                let cond_ty = crate::compiler::expression::emit_condition(
                    condition,
                    func,
                    ctx,
                    memory_layout,
                );
                crate::compiler::expression::emit_truthiness(func, ctx, &cond_ty);
                func.instruction(&Instruction::I32Eqz);
                func.instruction(&Instruction::BrIf(1));
                // What the condition left on the root stack goes before the
                // body, or a loop whose body leaves nothing would never drop
                // it.
                end_statement(func, ctx, calls, false);

                // Inner block: `continue` branches to its end, which falls through
                // to the back-edge below and re-evaluates the loop condition.
                func.instruction(&Instruction::Block(BlockType::Empty));
                ctx.block_depth += 1;
                let continue_level = ctx.block_depth;

                // Loop body
                ctx.loop_stack.push(LoopContext {
                    break_level,
                    continue_level,
                });
                compile_body(body, func, ctx, memory_layout);
                ctx.loop_stack.pop();

                ctx.block_depth -= 1;
                func.instruction(&Instruction::End); // end continue block

                // Jump back to the start of the loop
                func.instruction(&Instruction::Br(0));

                // End of loop and outer break block
                ctx.block_depth -= 1;
                func.instruction(&Instruction::End);
                ctx.block_depth -= 1;
                func.instruction(&Instruction::End);
            }
            IRStatement::Expression(expr) => {
                // Discard the result only when the expression actually leaves a
                // value. Calls like print() return None and push nothing, so an
                // unconditional drop would underflow the stack. String/bytes
                // values (e.g. a docstring statement) are an (offset, length)
                // pair and need two drops.
                let result_type = emit_expr(expr, func, ctx, memory_layout, None);
                match result_type {
                    IRType::None => {}
                    IRType::String | IRType::Bytes => {
                        func.instruction(&Instruction::Drop);
                        func.instruction(&Instruction::Drop);
                    }
                    _ => {
                        func.instruction(&Instruction::Drop);
                    }
                }
            }
            // `Class.var = v` (and `Class.var += v`, lowered to it) rebinds a
            // class variable: its global, under the class along the MRO that
            // defines it. Through a subclass that does not, Python makes a new
            // attribute of the subclass shadowing the base's, which is refused.
            IRStatement::AttributeAssign {
                object: IRExpr::Variable(class_name),
                attribute,
                value,
                ..
            } if !ctx.locals_map.contains_key(class_name)
                && crate::compiler::expression::static_class_target(ctx, class_name).is_some() =>
            {
                let class = crate::compiler::expression::static_class_target(ctx, class_name)
                    .expect("checked above");
                match crate::compiler::expression::class_var_global(ctx, &class, attribute) {
                    Some(key) if key == format!("{class}.{attribute}") => {
                        let added = ctx.declared_globals.insert(key.clone());
                        compile_body(
                            &IRBody {
                                statements: vec![IRStatement::Assign {
                                    target: key.clone(),
                                    value: value.clone(),
                                    var_type: None,
                                }],
                            },
                            func,
                            ctx,
                            memory_layout,
                        );
                        if added {
                            ctx.declared_globals.remove(&key);
                        }
                    }
                    Some(key) => ctx.report(format!(
                        "assigning '{class}.{attribute}' gives '{class}' an attribute of its own \
                         that shadows '{key}', which is not supported. Hint: assign it through \
                         the class that defines it"
                    )),
                    None => ctx.report(format!(
                        "assigning '{class}.{attribute}' adds a class attribute, which is not \
                         supported. Hint: define '{attribute}' in the class body"
                    )),
                }
            }
            // A JavaScript value's property.
            IRStatement::AttributeAssign {
                object,
                attribute,
                value,
                ..
            } if !ctx.js.is_empty() && infer_value_type(object, ctx) == IRType::JsProxy => {
                emit_expr(
                    &IRExpr::FunctionCall {
                        function_name: crate::compiler::js::intrinsic("set"),
                        arguments: vec![
                            object.clone(),
                            IRExpr::Const(IRConstant::String(attribute.clone())),
                            value.clone(),
                        ],
                    },
                    func,
                    ctx,
                    memory_layout,
                    None,
                );
            }
            // `el.textContent += "!"`: the property read as the kind of the
            // right-hand side (a str, an int, or a float, as Pyodide hands
            // it over), combined, and set.
            IRStatement::AttributeAugAssign {
                object,
                attribute,
                value,
                op,
            } if !ctx.js.is_empty() && infer_value_type(object, ctx) == IRType::JsProxy => {
                fn plain(e: &IRExpr) -> bool {
                    match e {
                        IRExpr::Variable(_) | IRExpr::Param(_) => true,
                        IRExpr::Attribute { object, .. } => plain(object),
                        _ => false,
                    }
                }
                let read = IRExpr::Attribute {
                    object: Box::new(object.clone()),
                    attribute: attribute.clone(),
                };
                let kind = match value {
                    IRExpr::Const(IRConstant::Int(_)) => IRType::Int,
                    IRExpr::Const(IRConstant::Float(_)) => IRType::Float,
                    IRExpr::Const(IRConstant::String(_)) => IRType::String,
                    other => infer_value_type(other, ctx),
                };
                let as_kind = match kind {
                    IRType::String => Some("as_str"),
                    IRType::Int => Some("as_int"),
                    IRType::Float => Some("float"),
                    _ => None,
                };
                match as_kind {
                    Some(conv) if plain(object) => emit_expr(
                        &IRExpr::FunctionCall {
                            function_name: crate::compiler::js::intrinsic("set"),
                            arguments: vec![
                                object.clone(),
                                IRExpr::Const(IRConstant::String(attribute.clone())),
                                IRExpr::BinaryOp {
                                    left: Box::new(IRExpr::FunctionCall {
                                        function_name: crate::compiler::js::intrinsic(conv),
                                        arguments: vec![read],
                                    }),
                                    right: Box::new(value.clone()),
                                    op: op.clone(),
                                },
                            ],
                        },
                        func,
                        ctx,
                        memory_layout,
                        None,
                    ),
                    _ => {
                        ctx.report(format!(
                            "an augmented assignment to the JavaScript property '{attribute}' \
                             is supported with a str, int, or float on the right of a variable's \
                             property. Hint: convert it, for example 'n: int = el.{attribute}' \
                             then 'el.{attribute} = n + 1'"
                        ));
                        IRType::None
                    }
                };
            }
            IRStatement::AttributeAssign {
                object,
                attribute,
                value,
                ..
            } => {
                // Emit the object reference (the store address) first; a WASM
                // store pops the value, then the address.
                let obj_type = emit_expr(object, func, ctx, memory_layout, None);

                // A named tuple's fields are set once, by its constructor.
                if let IRType::Class(class) = &obj_type {
                    let constructing = ctx.current_class.as_deref() == Some(class.as_str())
                        && ctx
                            .current_function
                            .as_deref()
                            .is_some_and(|f| f.ends_with("__init__"));
                    if crate::compiler::dunders::is_named_tuple(ctx, class) && !constructing {
                        ctx.report(format!(
                            "can't set attribute '{attribute}' of a '{class}': a named tuple \
                             cannot be changed. Hint: use _replace()"
                        ));
                    } else if crate::compiler::dunders::is_frozen(ctx, class) && !constructing {
                        ctx.report(format!(
                            "attribute '{attribute}' of '{class}' objects is not writable. Hint: \
                             use replace()"
                        ));
                    }
                }

                // `obj.attr = v` where `attr` is a `@property` compiles to its
                // setter: the instance pointer is already on the stack, so the
                // coerced value completes the (self, value) argument pair.
                if let IRType::Class(class_name) = &obj_type {
                    if let Some((setter_idx, owner)) = ctx
                        .get_class_info(class_name)
                        .and_then(|ci| ci.property_setters.get(attribute.as_str()).cloned())
                    {
                        // Overridden below the static class: the setter of
                        // the instance's own class.
                        let setters: Vec<(i32, Option<u32>)> = ctx
                            .classes_of(class_name)
                            .iter()
                            .map(|c| {
                                let own = c.property_setters.get(attribute.as_str());
                                (c.class_id, own.map(|(index, _)| *index))
                            })
                            .filter(|(_, index)| *index != Some(setter_idx))
                            .collect();
                        let instance = crate::compiler::equality::hold(ctx);
                        if !setters.is_empty() {
                            func.instruction(&Instruction::LocalTee(instance));
                        }
                        let param_types = ctx
                            .get_function_info(&format!("{owner}::{attribute}::setter"))
                            .map(|f| f.param_types.clone())
                            .unwrap_or_default();
                        let t = emit_expr(value, func, ctx, memory_layout, param_types.get(1));
                        if let Some(param) = param_types.get(1) {
                            let what = format!("assigning to '.{attribute}'");
                            ctx.check_class_store(&t, param, &what);
                            crate::compiler::expression::check_scalar_store(
                                ctx,
                                &t,
                                param,
                                &format!("the value assigned to '.{attribute}'"),
                            );
                        }
                        if matches!(t, IRType::String | IRType::Bytes) {
                            func.instruction(&Instruction::Drop);
                        }
                        if setters.is_empty() {
                            crate::compiler::expression::emit_user_call(func, ctx, setter_idx);
                        } else {
                            emit_overridden_setter(
                                func,
                                ctx,
                                attribute,
                                (setter_idx, param_types.get(1)),
                                instance,
                                &setters,
                            );
                        }
                        ctx.release_held();
                        // The setter's WASM result (implicit 0) is unused.
                        func.instruction(&Instruction::Drop);
                        return;
                    }
                }

                let field = match &obj_type {
                    IRType::Class(class_name) => lookup_field(ctx, class_name, attribute),
                    _ => None,
                };

                if let Some((field_offset, field_ty)) = field {
                    // The instance now has a value of its own, which its
                    // class's no longer stands for.
                    let flag = match &obj_type {
                        IRType::Class(class) => ctx.assigned_flag(class, attribute),
                        _ => None,
                    };
                    let flag = flag.map(|offset| (crate::compiler::equality::hold(ctx), offset));
                    if let Some((object, _)) = flag {
                        func.instruction(&Instruction::LocalTee(object));
                    }
                    // Stack: object_ptr. Emit the value coerced to the field's
                    // type, then store with the matching width (f64 for float
                    // fields, i32 otherwise). A string/bytes value is an
                    // (offset, length) pair but the field slot holds one word:
                    // drop the length and store the offset (reads rebuild the
                    // pair from the blob prefix).
                    let value_ty = emit_expr(value, func, ctx, memory_layout, Some(&field_ty));
                    let what = format!("assigning to '.{attribute}'");
                    ctx.check_class_store(&value_ty, &field_ty, &what);
                    crate::compiler::expression::check_scalar_store(
                        ctx,
                        &value_ty,
                        &field_ty,
                        &format!("the value assigned to '.{attribute}'"),
                    );
                    // Compiler-made fields (a generator's lifted iterator or
                    // dict) hold pointers their own reads know the type of.
                    if !attribute.starts_with("__") {
                        ctx.check_untyped_store(&value_ty, &field_ty, &what);
                    }
                    if matches!(value_ty, IRType::String | IRType::Bytes) {
                        func.instruction(&Instruction::Drop);
                    }
                    func.instruction(&store_field_instr(&field_ty, field_offset));
                    if let Some((object, offset)) = flag {
                        func.instruction(&Instruction::LocalGet(object));
                        func.instruction(&Instruction::I32Const(1));
                        func.instruction(&Instruction::I32Store(MemArg {
                            offset,
                            align: 2,
                            memory_index: 0,
                        }));
                        ctx.release_held();
                    }
                } else {
                    // A field the class does not declare in any method, or an
                    // object whose type is not known. The write used to be
                    // dropped here with nothing said; reading it back is already
                    // refused, and a write that goes nowhere is the same defect.
                    let what = match &obj_type {
                        IRType::Class(class_name) => format!(
                            "'{class_name}' has no attribute '{attribute}' to assign. Hint: \
                             set it in __init__ so the class knows the field"
                        ),
                        other => format!(
                            "cannot assign attribute '{attribute}' of a value of type '{}'. \
                             Hint: annotate the parameter or variable it is set through",
                            crate::type_to_string(other)
                        ),
                    };
                    ctx.report(what);
                    let t = emit_expr(value, func, ctx, memory_layout, None);
                    if matches!(t, IRType::String | IRType::Bytes) {
                        func.instruction(&Instruction::Drop);
                    }
                    func.instruction(&Instruction::Drop);
                    func.instruction(&Instruction::Drop);
                }
            }

            IRStatement::AugAssign { target, value, op } => {
                // `x OP= v` is `x = x OP v` for every immutable value, so it is
                // lowered to exactly that and shares the binary operator's
                // codegen. It used to carry a second, divergent copy of the
                // arithmetic: `line += "#"` added a length to an offset and left
                // `len(line)` at 0, `x /= 2` on an int divided as integers
                // (3.0 for 7 / 2), `x %= 2.0` subtracted the wrong way round,
                // and `%=` and `//=` truncated where Python floors.
                //
                // A name nothing assigned before is CPython's
                // UnboundLocalError (a module variable included, without a
                // `global` declaration). It reached the assignment below with
                // no variable reserved for it, and the compiler panicked.
                if ctx.get_local_info(target).is_none() && !assigns_module_global(ctx, target) {
                    ctx.report(format!(
                        "cannot access local variable '{target}' where it is not associated \
                         with a value: '{target} {}= ...' reads it before anything assigns it",
                        crate::compiler::expression::operator_symbol(op)
                    ));
                    return;
                }
                let local_ty = ctx
                    .get_local_info(target)
                    .map(|info| info.var_type.clone())
                    .or_else(|| {
                        assigns_module_global(ctx, target)
                            .then(|| ctx.module_global_types.get(target).cloned())
                            .flatten()
                    })
                    .unwrap_or(IRType::Unknown);
                match &local_ty {
                    // A list is the one mutable target: `xs += ys` extends it in
                    // place, so another name for the same list sees the growth.
                    // Rebinding to `xs + ys` would leave that other name behind.
                    IRType::List(_) if matches!(op, IROp::Add) => {
                        let extend = IRStatement::Expression(IRExpr::MethodCall {
                            object: Box::new(IRExpr::Variable(target.clone())),
                            method_name: "extend".to_string(),
                            arguments: vec![value.clone()],
                        });
                        compile_body(
                            &IRBody {
                                statements: vec![extend],
                            },
                            func,
                            ctx,
                            memory_layout,
                        );
                    }
                    // `d |= other` updates the dict in place, and the set
                    // operators update a set in place, as Python's do.
                    IRType::Dict(_, _) | IRType::Set(_)
                        if in_place_method(&local_ty, op).is_some() =>
                    {
                        let update = IRStatement::Expression(IRExpr::MethodCall {
                            object: Box::new(IRExpr::Variable(target.clone())),
                            method_name: in_place_method(&local_ty, op)
                                .expect("checked")
                                .to_string(),
                            arguments: vec![value.clone()],
                        });
                        compile_body(
                            &IRBody {
                                statements: vec![update],
                            },
                            func,
                            ctx,
                            memory_layout,
                        );
                    }
                    IRType::List(_)
                    | IRType::Dict(_, _)
                    | IRType::Set(_)
                    | IRType::Tuple(_)
                    | IRType::VarTuple(_) => {
                        ctx.report(format!(
                            "augmented assignment '{target} {}= ...' on a {} is not supported",
                            crate::compiler::expression::operator_symbol(op),
                            crate::type_to_string(&local_ty)
                        ));
                    }
                    // `x /= y` on an int makes `x` a float in Python, and a
                    // local's width is fixed for the whole function: storing
                    // 3.5 back into an i32 slot would answer 3.
                    IRType::Int | IRType::Bool if matches!(op, IROp::Div) => {
                        ctx.report(format!(
                            "'{target} /= ...' makes '{target}' a float, but it holds an int \
                             here. Hint: start it as a float (for example '{target} = 7.0'), or \
                             use '//=' for floor division"
                        ));
                    }
                    _ => {
                        let rebind = IRStatement::Assign {
                            target: target.clone(),
                            value: IRExpr::BinaryOp {
                                left: Box::new(IRExpr::Variable(target.clone())),
                                right: Box::new(value.clone()),
                                op: op.clone(),
                            },
                            var_type: None,
                        };
                        compile_body(
                            &IRBody {
                                statements: vec![rebind],
                            },
                            func,
                            ctx,
                            memory_layout,
                        );
                    }
                }
            }

            IRStatement::AttributeAugAssign {
                object,
                attribute,
                value,
                op,
            } => {
                // `obj.attr OP= v` is `obj.attr = obj.attr OP v`, and is lowered
                // to exactly that, so it shares the binary operator's codegen and
                // the ordinary attribute read and write (a `@property` goes
                // through its getter and setter, a missing field is refused).
                // The arm this replaces had its own arithmetic, with every defect
                // of the local-variable version, held the object pointer in a
                // scratch local while the value was emitted (so a value that did
                // any work overwrote it), and silently did nothing for a field
                // the class does not have.
                //
                // The rewrite evaluates `obj` twice, which is only Python's
                // meaning when evaluating it has no effect: a name, or a chain of
                // attributes off one.
                fn is_plain_path(expr: &IRExpr) -> bool {
                    match expr {
                        // A captured variable is read out of its cell, which
                        // is as free of effects as reading a local.
                        IRExpr::Variable(_) | IRExpr::Param(_) | IRExpr::CellLoad { .. } => true,
                        IRExpr::Attribute { object, .. } => is_plain_path(object),
                        _ => false,
                    }
                }
                if !is_plain_path(object) {
                    ctx.report(format!(
                        "augmented assignment to '.{attribute}' of a computed object is not \
                         supported. Hint: assign the object to a variable first"
                    ));
                    return;
                }
                // A module variable's instance is typed by the module's
                // globals: reading the locals alone, `a.xs += ys` at the top
                // level made a new list, and another name for the old one
                // did not see it grow.
                let class = static_path_type(object, ctx)
                    .filter(|ty| !matches!(ty, IRType::Unknown))
                    .unwrap_or_else(|| infer_value_type(object, ctx));
                let field_ty = match &class {
                    IRType::Class(class_name) => {
                        lookup_field(ctx, class_name, attribute).map(|(_, t)| t)
                    }
                    _ => None,
                }
                .unwrap_or(IRType::Unknown);
                // Changed in place, a class variable's collection is also the
                // instance's own from then on.
                let keeps = matches!(&class, IRType::Class(c)
                    if ctx.assigned_flag(c, attribute).is_some());
                let target = IRExpr::Attribute {
                    object: Box::new(object.clone()),
                    attribute: attribute.clone(),
                };
                let lowered = match (&field_ty, op) {
                    // A list field is extended in place, as `xs += ys` is.
                    (IRType::List(_), IROp::Add) => IRStatement::Expression(IRExpr::MethodCall {
                        object: Box::new(target),
                        method_name: "extend".to_string(),
                        arguments: vec![value.clone()],
                    }),
                    (IRType::Dict(_, _) | IRType::Set(_), _)
                        if in_place_method(&field_ty, op).is_some() =>
                    {
                        IRStatement::Expression(IRExpr::MethodCall {
                            object: Box::new(target),
                            method_name: in_place_method(&field_ty, op)
                                .expect("checked")
                                .to_string(),
                            arguments: vec![value.clone()],
                        })
                    }
                    (
                        IRType::List(_)
                        | IRType::Dict(_, _)
                        | IRType::Set(_)
                        | IRType::Tuple(_)
                        | IRType::VarTuple(_),
                        _,
                    ) => {
                        ctx.report(format!(
                            "augmented assignment '.{attribute} {}= ...' on a {} is not supported",
                            crate::compiler::expression::operator_symbol(op),
                            crate::type_to_string(&field_ty)
                        ));
                        return;
                    }
                    (IRType::Int | IRType::Bool, IROp::Div) => {
                        ctx.report(format!(
                            "'.{attribute} /= ...' makes the field a float, but it holds an int. \
                             Hint: start it as a float, or use '//=' for floor division"
                        ));
                        return;
                    }
                    _ => IRStatement::AttributeAssign {
                        object: object.clone(),
                        attribute: attribute.clone(),
                        value: IRExpr::BinaryOp {
                            left: Box::new(target),
                            right: Box::new(value.clone()),
                            op: op.clone(),
                        },
                        annotation: None,
                    },
                };
                let mut statements = vec![lowered];
                if keeps && matches!(statements[0], IRStatement::Expression(_)) {
                    statements.push(IRStatement::AttributeAssign {
                        object: object.clone(),
                        attribute: attribute.clone(),
                        value: IRExpr::Attribute {
                            object: Box::new(object.clone()),
                            attribute: attribute.clone(),
                        },
                        annotation: None,
                    });
                }
                compile_body(&IRBody { statements }, func, ctx, memory_layout);
            }

            // A JavaScript value walked by JavaScript's iteration protocol.
            IRStatement::For {
                target,
                iterable,
                body,
                else_body,
            } if crate::compiler::js::walks_js(iterable, ctx) => {
                let seq = ctx.for_loop_seq;
                ctx.for_loop_seq += 1;
                if else_body.is_some() {
                    ctx.report("a 'for' loop's 'else' over a JavaScript value is not supported");
                }
                let lowered = crate::compiler::js::lower_for(seq, target, iterable, body);
                compile_body(&lowered, func, ctx, memory_layout);
            }
            IRStatement::For {
                target,
                iterable,
                body,
                else_body: _,
            } => {
                // Proper for loop implementation that iterates over lists
                // Allocate locals for loop variables:
                // - iterator_ptr: pointer to the list/iterable
                // - loop_counter: current index in the list
                // - list_length: length of the list

                // Reuse the iterator helper locals reserved for this loop during
                // the scan, replaying the same sequence numbering.
                let seq = ctx.for_loop_seq;
                ctx.for_loop_seq += 1;
                let iterator_ptr_idx = ctx
                    .get_local_index(&format!("__iter_ptr_{seq}"))
                    .expect("iterator ptr local not reserved");
                let loop_counter_idx = ctx
                    .get_local_index(&format!("__iter_idx_{seq}"))
                    .expect("iterator idx local not reserved");
                let list_length_idx = ctx
                    .get_local_index(&format!("__iter_len_{seq}"))
                    .expect("iterator len local not reserved");
                let key_idx = ctx
                    .get_local_index(&format!("__iter_key_{seq}"))
                    .expect("iterator key local not reserved");
                let key_hi_idx = ctx
                    .get_local_index(&format!("__iter_khi_{seq}"))
                    .expect("iterator key high-word local not reserved");
                let target_idx = ctx
                    .get_local_index(target)
                    .expect("Target variable not found");
                // Each iteration drops what the loop's own code left on the
                // root stack (the iterable is kept by its local, and the
                // target by its own) before the body runs.
                let calls = func.runtime_calls();

                // `for line in sys.stdin`: a line at a time, newline kept,
                // until the end of input.
                if crate::compiler::host::std_stream(ctx, iterable) == Some(0) {
                    if let Some(info) = ctx.locals_map.get_mut(target) {
                        info.var_type = IRType::String;
                    }
                    func.make_eligible(target_idx);
                    let len_companion = ctx.get_local_index(&strlen_local_name(target));
                    let read_line = ctx.helper(crate::compiler::runtime::Helper::ReadLine {
                        keep_newline: true,
                        whole: false,
                    });
                    func.instruction(&Instruction::Block(BlockType::Empty));
                    ctx.block_depth += 1;
                    let break_level = ctx.block_depth;
                    func.instruction(&Instruction::Loop(BlockType::Empty));
                    ctx.block_depth += 1;
                    func.instruction(&Instruction::Call(read_line));
                    func.instruction(&Instruction::LocalSet(ctx.temp_local));
                    emit_post_call_check(func, ctx);
                    func.instruction(&Instruction::LocalGet(ctx.temp_local));
                    func.instruction(&Instruction::I32Eqz);
                    func.instruction(&Instruction::BrIf(1));
                    func.instruction(&Instruction::LocalGet(ctx.temp_local));
                    func.instruction(&Instruction::LocalSet(target_idx));
                    if let Some(len_idx) = len_companion {
                        func.instruction(&Instruction::LocalGet(ctx.temp_local));
                        func.instruction(&Instruction::I32Const(4));
                        func.instruction(&Instruction::I32Sub);
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::LocalSet(len_idx));
                    }
                    end_statement(func, ctx, calls, false);
                    func.instruction(&Instruction::Block(BlockType::Empty));
                    ctx.block_depth += 1;
                    let continue_level = ctx.block_depth;
                    ctx.loop_stack.push(LoopContext {
                        break_level,
                        continue_level,
                    });
                    compile_body(body, func, ctx, memory_layout);
                    ctx.loop_stack.pop();
                    ctx.block_depth -= 1;
                    func.instruction(&Instruction::End);
                    func.instruction(&Instruction::Br(0));
                    ctx.block_depth -= 1;
                    func.instruction(&Instruction::End);
                    ctx.block_depth -= 1;
                    func.instruction(&Instruction::End);
                    return;
                }

                // Evaluate the iterable (should return a pointer to list or value).
                let walk_class = walk_kind(iterable, ctx);
                let iterable_type = emit_expr(iterable, func, ctx, memory_layout, None);
                let iterable_type = match iterable_type {
                    // A string, a dict, and a set are walked in place, below,
                    // so the loop sees what the body does to them as CPython's
                    // iterators do.
                    t @ (IRType::String | IRType::Dict(..) | IRType::Set(_)) => t,
                    other => crate::compiler::expression::emit_as_sequence(func, ctx, other),
                };

                // Give the loop variable the element's type. The scan pass runs
                // before any list variable has a known element type, so it left
                // the target `Unknown` and a string element could not have a
                // method called on it. Codegen does know, so record it here,
                // before the body is compiled.
                // Iterating a dict binds its *keys*, so the loop variable
                // takes the key type, exactly as a list's binds the element.
                let bound_elem = match &iterable_type {
                    IRType::List(elem) | IRType::VarTuple(elem) | IRType::Set(elem) => {
                        Some((**elem).clone())
                    }
                    IRType::Dict(key, _) => Some((**key).clone()),
                    _ => None,
                };
                // Every element type that lives in the loop variable's i32 slot
                // is adopted, not only strings: a list of lists bound each row
                // untyped, so `sum(row)` over `for row in board` answered the
                // row's pointer. A float element is an f64 slot, which the scan
                // already allocated as such, so it is left alone here.
                if let Some(elem) = bound_elem {
                    if matches!(
                        elem,
                        IRType::String
                            | IRType::Bytes
                            | IRType::List(_)
                            | IRType::Dict(_, _)
                            | IRType::Set(_)
                            | IRType::Tuple(_)
                            | IRType::VarTuple(_)
                            | IRType::Class(_)
                            | IRType::Int
                            | IRType::Bool
                    ) {
                        if let Some(info) = ctx.locals_map.get_mut(target) {
                            // A string element always wins, as it did before;
                            // the other kinds only fill in a variable the scan
                            // left untyped.
                            let is_str = matches!(elem, IRType::String | IRType::Bytes);
                            if is_str || matches!(info.var_type, IRType::Unknown) {
                                info.var_type = elem;
                                // A variable the scan typed as a number
                                // holds a reference from here on.
                                func.make_eligible(target_idx);
                            }
                        }
                    }
                }

                let walked = iterable_type.clone();
                match iterable_type {
                    IRType::String => {
                        // `for ch in s` binds each character as its own
                        // one-character string. This used to share the
                        // collection arm below, which reads a length from
                        // `ptr + 0` and a data pointer from the collection
                        // header; a string has neither (it is an `(offset,
                        // length)` pair), so the loop walked unrelated memory
                        // and trapped. The loop state lives in the per-loop
                        // locals, and each character is built before the body
                        // runs, so the scratch locals are free to use here.
                        func.instruction(&Instruction::LocalSet(list_length_idx));
                        func.instruction(&Instruction::LocalSet(iterator_ptr_idx));
                        // The iterable is in its own local now: what working
                        // it out left on the root stack goes once, here, and
                        // each time round only what binding the target left.
                        end_statement(func, ctx, calls, false);
                        let calls = func.runtime_calls();
                        if let Some(info) = ctx.locals_map.get_mut(target) {
                            info.var_type = IRType::String;
                        }
                        func.make_eligible(target_idx);
                        let len_companion = ctx.get_local_index(&strlen_local_name(target));

                        func.instruction(&Instruction::I32Const(0));
                        func.instruction(&Instruction::LocalSet(loop_counter_idx));

                        func.instruction(&Instruction::Block(BlockType::Empty));
                        ctx.block_depth += 1;
                        let break_level = ctx.block_depth;
                        func.instruction(&Instruction::Loop(BlockType::Empty));
                        ctx.block_depth += 1;

                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        func.instruction(&Instruction::LocalGet(list_length_idx));
                        func.instruction(&Instruction::I32GeS);
                        func.instruction(&Instruction::BrIf(1));

                        crate::compiler::expression::emit_char_at(
                            func,
                            ctx,
                            iterator_ptr_idx,
                            loop_counter_idx,
                            ctx.temp_local,
                            ctx.temp_local + 1,
                            ctx.temp_local + 2,
                        );
                        match len_companion {
                            Some(len_idx) => func.instruction(&Instruction::LocalSet(len_idx)),
                            None => func.instruction(&Instruction::Drop),
                        };
                        func.instruction(&Instruction::LocalSet(target_idx));
                        end_statement(func, ctx, calls, false);

                        func.instruction(&Instruction::Block(BlockType::Empty));
                        ctx.block_depth += 1;
                        let continue_level = ctx.block_depth;
                        ctx.loop_stack.push(LoopContext {
                            break_level,
                            continue_level,
                        });
                        compile_body(body, func, ctx, memory_layout);
                        ctx.loop_stack.pop();
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);

                        // On to the next character: the counter is a byte
                        // offset, and a character is one to four bytes.
                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        crate::compiler::unicode::emit_width_at(
                            func,
                            iterator_ptr_idx,
                            loop_counter_idx,
                            ctx.temp_local,
                        );
                        func.instruction(&Instruction::I32Add);
                        func.instruction(&Instruction::LocalSet(loop_counter_idx));
                        func.instruction(&Instruction::Br(0));

                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);
                    }
                    ref iter_ty @ (IRType::List(_)
                    | IRType::VarTuple(_)
                    | IRType::Dict(_, _)
                    | IRType::Set(_)) => {
                        // Lists store one COLLECTION_SLOT (8 bytes) per element.
                        // A dict entry is a key slot followed by a value slot,
                        // and `for k in d` walks the keys, so it strides two
                        // slots at a time. Iterating a dict used to fall through
                        // to the branch below and read whatever the stride
                        // happened to land on, so `for k in d` over three keys
                        // counted 131072. A set is walked bucket by bucket
                        // through its table, as CPython's iterator walks it.
                        let walk = Walk::of(iter_ty, walk_class);
                        let elem_stride = walk.stride();
                        // A float list binds each element as f64 (the loop var was
                        // typed Float by the scan); everything else loads an i32.
                        let target_is_float =
                            matches!(get_local_type_by_index(ctx, target_idx), IRType::Float);
                        // Store the pointer to the collection
                        func.instruction(&Instruction::LocalSet(iterator_ptr_idx));
                        // The iterable is in its own local now: what working
                        // it out left on the root stack goes once, here, and
                        // each time round only what binding the target left.
                        end_statement(func, ctx, calls, false);
                        let calls = func.runtime_calls();

                        // The size when the loop starts, which a dict's or a
                        // set's iterator holds it to. A list's iterator walks
                        // to wherever its end is by then, so the list's
                        // length is read again each time round instead.
                        func.instruction(&Instruction::LocalGet(iterator_ptr_idx));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::LocalSet(list_length_idx));

                        // Initialize loop counter to 0
                        func.instruction(&Instruction::I32Const(0));
                        func.instruction(&Instruction::LocalSet(loop_counter_idx));

                        // Loop structure. Outer block is the `break` target.
                        func.instruction(&Instruction::Block(BlockType::Empty));
                        ctx.block_depth += 1;
                        let break_level = ctx.block_depth;
                        func.instruction(&Instruction::Loop(BlockType::Empty));
                        ctx.block_depth += 1;

                        let state = WalkState {
                            ptr: iterator_ptr_idx,
                            at: loop_counter_idx,
                            len: list_length_idx,
                            key: key_idx,
                            key_hi: key_hi_idx,
                        };
                        let key_held = match walk {
                            Walk::Dict {
                                float_key: true, ..
                            } => KeyHeld::Halves(key_idx, key_hi_idx),
                            _ => KeyHeld::Word(key_idx),
                        };
                        emit_walk_check(
                            func,
                            ctx,
                            walk,
                            iterator_ptr_idx,
                            list_length_idx,
                            LastAt::BeforeNext(loop_counter_idx),
                            key_held,
                        );
                        emit_walk_past_end(func, walk, state);
                        func.instruction(&Instruction::BrIf(1)); // Break if past the end

                        // Load element from list[counter]. The elements live in
                        // the block the region's data pointer names, so the
                        // address is that block plus counter*stride; growing the
                        // list mid-iteration moves the block, and reading it
                        // through the header each time is what keeps the loop
                        // looking at the live elements.
                        emit_walk_slot(func, walk, state, elem_stride);
                        if let Walk::Dict { float_key, .. } = walk {
                            emit_walk_keep_key(func, ctx, state, float_key);
                        }
                        let elem_arg = MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        };
                        if target_is_float {
                            func.instruction(&Instruction::F64Load(elem_arg));
                        } else {
                            func.instruction(&Instruction::I32Load(elem_arg));
                        }

                        // Store element in target variable
                        func.instruction(&Instruction::LocalSet(target_idx));

                        // A string element is stored as its offset alone, so the
                        // loop variable's length comes from the blob's own prefix
                        // word. Without it `len(w)` read whatever the companion
                        // happened to hold.
                        if matches!(
                            get_local_type_by_index(ctx, target_idx),
                            IRType::String | IRType::Bytes
                        ) {
                            if let Some(len_idx) = ctx.get_local_index(&strlen_local_name(target)) {
                                func.instruction(&Instruction::LocalGet(target_idx));
                                func.instruction(&Instruction::I32Const(
                                    crate::ir::STRING_LEN_PREFIX as i32,
                                ));
                                func.instruction(&Instruction::I32Sub);
                                func.instruction(&Instruction::I32Load(MemArg {
                                    offset: 0,
                                    align: 2,
                                    memory_index: 0,
                                }));
                                func.instruction(&Instruction::LocalSet(len_idx));
                            }
                        }

                        end_statement(func, ctx, calls, false);

                        // Inner block: `continue` lands at its end, which falls
                        // through to the counter increment below.
                        func.instruction(&Instruction::Block(BlockType::Empty));
                        ctx.block_depth += 1;
                        let continue_level = ctx.block_depth;

                        // Execute the loop body
                        ctx.loop_stack.push(LoopContext {
                            break_level,
                            continue_level,
                        });
                        compile_body(body, func, ctx, memory_layout);
                        ctx.loop_stack.pop();
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End); // end continue block

                        // Increment counter
                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        func.instruction(&Instruction::I32Const(1));
                        func.instruction(&Instruction::I32Add);
                        func.instruction(&Instruction::LocalSet(loop_counter_idx));

                        // Loop back
                        func.instruction(&Instruction::Br(0));

                        // End of loop and break block
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);
                    }
                    IRType::Range => {
                        if let Some(info) = ctx.locals_map.get_mut(target) {
                            if matches!(info.var_type, IRType::Unknown) {
                                info.var_type = IRType::Int;
                            }
                        }
                        // Range object layout: [start:i32][stop:i32][step:i32][current:i32]
                        func.instruction(&Instruction::LocalSet(iterator_ptr_idx));
                        // The iterable is in its own local now: what working
                        // it out left on the root stack goes once, here, and
                        // each time round only what binding the target left.
                        end_statement(func, ctx, calls, false);
                        let calls = func.runtime_calls();

                        // The loop counts in its own local from start, and the
                        // target is bound to each value as the body begins:
                        // counting in the target left it at the stop value
                        // after the loop (CPython leaves the last value),
                        // overwrote it for an empty range, and let the body's
                        // assignments to it change the iteration.
                        func.instruction(&Instruction::LocalGet(iterator_ptr_idx));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::LocalSet(loop_counter_idx));

                        // Loop structure. Outer block is the `break` target.
                        func.instruction(&Instruction::Block(BlockType::Empty));
                        ctx.block_depth += 1;
                        let break_level = ctx.block_depth;
                        func.instruction(&Instruction::Loop(BlockType::Empty));
                        ctx.block_depth += 1;

                        // Load stop and step for comparison
                        func.instruction(&Instruction::LocalGet(iterator_ptr_idx));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 4,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::LocalSet(list_length_idx));

                        // Break condition depends on the sign of step, which may
                        // be dynamic, so branch on it at runtime:
                        //   step > 0  -> stop iterating once current >= stop
                        //   step <= 0 -> stop iterating once current <= stop
                        // (A single ascending `current >= stop` test would make a
                        // descending range, e.g. range(10, 0, -1), exit immediately.)
                        func.instruction(&Instruction::LocalGet(iterator_ptr_idx));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 8,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::I32Const(0));
                        func.instruction(&Instruction::I32GtS); // step > 0
                        func.instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        func.instruction(&Instruction::LocalGet(list_length_idx));
                        func.instruction(&Instruction::I32GeS); // current >= stop
                        func.instruction(&Instruction::Else);
                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        func.instruction(&Instruction::LocalGet(list_length_idx));
                        func.instruction(&Instruction::I32LeS); // current <= stop
                        func.instruction(&Instruction::End);
                        func.instruction(&Instruction::BrIf(1)); // Break if true
                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        func.set_number_local(target_idx);
                        end_statement(func, ctx, calls, false);

                        // Inner block: `continue` lands at its end, which falls
                        // through to the step increment below.
                        func.instruction(&Instruction::Block(BlockType::Empty));
                        ctx.block_depth += 1;
                        let continue_level = ctx.block_depth;

                        // Execute the loop body
                        ctx.loop_stack.push(LoopContext {
                            break_level,
                            continue_level,
                        });
                        compile_body(body, func, ctx, memory_layout);
                        ctx.loop_stack.pop();
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End); // end continue block

                        // Increment by step
                        func.instruction(&Instruction::LocalGet(loop_counter_idx));
                        func.instruction(&Instruction::LocalGet(iterator_ptr_idx));
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: 8,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::I32Add);
                        func.instruction(&Instruction::LocalSet(loop_counter_idx));

                        // Loop back
                        func.instruction(&Instruction::Br(0));

                        // End of loop and break block
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);
                        ctx.block_depth -= 1;
                        func.instruction(&Instruction::End);
                    }
                    other => {
                        // Anything else is not iterable here. This counted
                        // the value down as if it were a length, so
                        // `for x in 5` ran five times and an untyped value
                        // was walked as a count.
                        let words = if matches!(other, IRType::Bytes) { 2 } else { 1 };
                        for _ in 0..words {
                            func.instruction(&Instruction::Drop);
                        }
                        let shown = crate::compiler::operators::python_type_name(&other);
                        ctx.report(format!(
                            "a 'for' loop over a value of type '{shown}' is not supported: it is \
                             not iterable, or its type is not known here. Hint: annotate the \
                             value, for example ': List[int]'"
                        ));
                    }
                }
                // The loop held what it walked, and lets go of it here.
                if !ctx.finalizer_reach.is_empty() {
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::LocalSet(iterator_ptr_idx));
                    ctx.note_drop(&walked);
                }
            }

            IRStatement::TryExcept {
                try_body,
                except_handlers,
                finally_body,
            } => {
                // The try body runs inside a block whose end is the handler
                // dispatch below. A `raise` in the body (or a call that comes
                // back with an exception pending) branches there, so the rest
                // of the body is skipped, exactly as Python skips it. Falling
                // off the end of the body reaches the same dispatch with no
                // exception pending, which is the ordinary path.
                //
                // With a `finally`, the body and the handlers run inside one
                // more block, whose end is the `finally`: an exception a
                // handler raises (a bare `raise` included) goes there first
                // and is pending again after it. It used to go straight to
                // the enclosing `try`, so the `finally` never ran.
                if finally_body.is_some() {
                    func.instruction(&Instruction::Block(BlockType::Empty));
                    ctx.block_depth += 1;
                    ctx.try_stack.push(ctx.block_depth);
                }
                func.instruction(&Instruction::Block(BlockType::Empty));
                ctx.block_depth += 1;
                ctx.try_stack.push(ctx.block_depth);

                compile_body(try_body, func, ctx, memory_layout);

                // Leaving the body ends the region this `try` protects: an
                // exception raised in a handler belongs to the enclosing try,
                // not to this one.
                ctx.try_stack.pop();
                ctx.block_depth -= 1;
                func.instruction(&Instruction::End);

                // Dispatch. Nothing pending means the body completed.
                func.instruction(&Instruction::GlobalGet(EXC_TYPE_GLOBAL));
                func.instruction(&Instruction::I32Eqz);

                // If no exception (flag == 0), skip all except handlers and go to finally
                func.instruction(&Instruction::If(BlockType::Empty));
                // The dispatch if/else frame wraps every handler body, so a
                // break/continue inside a handler is one level deeper.
                ctx.block_depth += 1;

                // If an exception occurred, check handlers
                func.instruction(&Instruction::Else);

                // Try to match exception handlers
                for handler in except_handlers.iter() {
                    // A bare `except:` catches anything pending; a named
                    // class catches its instances and its subclasses'.
                    let catch_all = handler.exception_types.is_empty();
                    for name in &handler.exception_types {
                        if !crate::compiler::exceptions::is_exception_class(ctx, name) {
                            ctx.report(format!(
                                "except {name}: '{name}' is not an exception class this \
                                 program can raise (catching classes that do not inherit \
                                 from BaseException is a TypeError in CPython)"
                            ));
                        }
                    }

                    let alias = handler.name.as_ref().map(|name| {
                        let local = handler_alias(ctx);
                        (name.clone(), local.clone(), bind_alias(ctx, name, &local))
                    });
                    let unbind = |ctx: &mut CompilationContext, alias: Option<(String, String, Option<LocalInfo>)>| {
                        if let Some((name, _, saved)) = alias {
                            unbind_alias(ctx, &name, saved);
                        }
                    };
                    if catch_all {
                        enter_handler(func, ctx, handler.name.as_ref());
                        compile_body(&handler.body, func, ctx, memory_layout);
                        leave_handler(func, ctx, handler.name.as_ref());
                        ctx.reraise_codes.pop();
                        unbind(ctx, alias);
                        // Nothing after a catch-all can run.
                        break;
                    }

                    func.instruction(&Instruction::Block(BlockType::Empty));
                    // This per-handler block wraps the handler body.
                    ctx.block_depth += 1;

                    // Does the pending type match any of the names this
                    // handler lists? `except (A, B):` matches either.
                    for (i, name) in handler.exception_types.iter().enumerate() {
                        crate::compiler::exceptions::emit_pending_is(func, ctx, name);
                        if i > 0 {
                            func.instruction(&Instruction::I32Or);
                        }
                    }
                    func.instruction(&Instruction::I32Eqz);
                    func.instruction(&Instruction::BrIf(0)); // no match: next handler

                    enter_handler(func, ctx, handler.name.as_ref());
                    compile_body(&handler.body, func, ctx, memory_layout);
                    leave_handler(func, ctx, handler.name.as_ref());
                    ctx.reraise_codes.pop();
                    unbind(ctx, alias);

                    ctx.block_depth -= 1;
                    func.instruction(&Instruction::End);
                }

                // Close the exception-dispatch if/else. Each typed handler opens
                // and closes its own block, so only this `If` remains open here;
                // a second `End` would close the function frame early.
                ctx.block_depth -= 1;
                func.instruction(&Instruction::End);
                // The handlers' region ends where the `finally` begins.
                if finally_body.is_some() {
                    ctx.try_stack.pop();
                    ctx.block_depth -= 1;
                    func.instruction(&Instruction::End);
                }

                // `finally` runs on every path that reaches here: the body
                // completed, a handler caught, or no handler matched and the
                // exception is still pending. (The `return`/`break`/`continue`
                // paths jump past this point, so `ir::context_managers` puts a
                // copy of the body ahead of each of them.)
                if let Some(finally_body) = finally_body {
                    // An exception in flight waits in two locals while the
                    // `finally` body runs, so each call there is not taken
                    // for one that raised, and is pending again after it. One
                    // the body raises itself replaces it, as in CPython.
                    let (code, value) = finally_locals(ctx);
                    let code = ctx.get_local_index(&code).expect("the scan reserves it");
                    let value = ctx.get_local_index(&value).expect("the scan reserves it");
                    func.instruction(&Instruction::GlobalGet(EXC_TYPE_GLOBAL));
                    func.instruction(&Instruction::LocalSet(code));
                    func.instruction(&Instruction::GlobalGet(EXC_VALUE_GLOBAL));
                    func.instruction(&Instruction::LocalSet(value));
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::GlobalSet(EXC_TYPE_GLOBAL));
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::GlobalSet(EXC_VALUE_GLOBAL));
                    compile_body(finally_body, func, ctx, memory_layout);
                    func.instruction(&Instruction::LocalGet(code));
                    func.instruction(&Instruction::GlobalSet(EXC_TYPE_GLOBAL));
                    func.instruction(&Instruction::LocalGet(value));
                    func.instruction(&Instruction::GlobalSet(EXC_VALUE_GLOBAL));
                    func.instruction(&Instruction::I32Const(0));
                    func.instruction(&Instruction::LocalSet(value));
                }

                // Still pending means no handler matched, so this `try` does
                // not stop the exception: keep unwinding.
                func.instruction(&Instruction::GlobalGet(EXC_TYPE_GLOBAL));
                func.instruction(&Instruction::If(BlockType::Empty));
                emit_exception_transfer(func, ctx, 1);
                func.instruction(&Instruction::End);
            }

            IRStatement::With { .. } => {
                // `with` is rewritten into explicit `__enter__`/`__exit__`
                // calls by `ir::context_managers` before codegen runs, so a
                // surviving one means that pass missed a body.
                unreachable!(
                    "`with` statement reached codegen; it should have been desugared by \
                     ir::context_managers::desugar_with_statements"
                );
            }

            // The statement form, `__import__("m")` on its own line. It used
            // to store the name into a local and report success; the
            // expression form was already refused.
            IRStatement::DynamicImport { .. } => {
                ctx.report(
                    "a dynamic import (importlib.import_module or __import__) is not supported; \
                     modules are linked at compile time. Hint: use an import statement",
                );
            }

            // `x[i] = v` of a JavaScript value. `x[i] += v` (lowered to
            // `x[i] = x[i] + v`) reads the item as the kind of what it is
            // combined with, as a property's augmented assignment does.
            IRStatement::IndexAssign {
                container,
                index,
                value,
            } if !ctx.js.is_empty() && infer_value_type(container, ctx) == IRType::JsProxy => {
                let value = match value {
                    IRExpr::BinaryOp { left, right, op }
                        if matches!(
                            left.as_ref(),
                            IRExpr::Indexing { container: c, index: i }
                                if format!("{c:?}") == format!("{container:?}")
                                    && format!("{i:?}") == format!("{index:?}")
                        ) =>
                    {
                        let kind = match right.as_ref() {
                            IRExpr::Const(IRConstant::Int(_)) => IRType::Int,
                            IRExpr::Const(IRConstant::Float(_)) => IRType::Float,
                            IRExpr::Const(IRConstant::String(_)) => IRType::String,
                            other => infer_value_type(other, ctx),
                        };
                        let conv = match kind {
                            IRType::String => "as_str",
                            IRType::Int => "as_int",
                            IRType::Float => "float",
                            _ => {
                                ctx.report(
                                    "an augmented assignment to an item of a JavaScript value \
                                     is supported with a str, int, or float on the right. Hint: \
                                     convert the item first, for example 'n: int = x[i]' then \
                                     'x[i] = n + 1'",
                                );
                                return;
                            }
                        };
                        IRExpr::BinaryOp {
                            left: Box::new(IRExpr::FunctionCall {
                                function_name: crate::compiler::js::intrinsic(conv),
                                arguments: vec![(**left).clone()],
                            }),
                            right: right.clone(),
                            op: op.clone(),
                        }
                    }
                    other => other.clone(),
                };
                emit_expr(
                    &IRExpr::FunctionCall {
                        function_name: crate::compiler::js::intrinsic("set_item"),
                        arguments: vec![container.clone(), index.clone(), value],
                    },
                    func,
                    ctx,
                    memory_layout,
                    None,
                );
            }
            IRStatement::IndexAssign {
                container,
                index,
                value,
            } => {
                // Get container type to determine storage strategy
                let container_type = emit_expr(container, func, ctx, memory_layout, None);

                // The container and the key are held across the emission of the
                // key and the value, which is arbitrary codegen over the scratch
                // run, so they live in locals reserved for this statement and are
                // moved into `temp_local` / `temp_local + 1` only once the value
                // is stashed. They used to sit in those scratch locals the whole
                // time, so `xs[1] = ys[2]` or `d[s[i]] = 1` had the container
                // pointer overwritten by the nested index and wrote through
                // whatever was left in it.
                func.instruction(&Instruction::LocalSet(ctx.assign_container_local));

                // A float-keyed dict keeps its key as an f64 so `d[1.5] = x`
                // matches the f64-stored key; list/tuple indices and other dict
                // keys stay i32. Hint the index accordingly.
                let key_is_float = matches!(
                    &container_type,
                    IRType::Dict(k, _) if matches!(k.as_ref(), IRType::Float)
                );
                let index_hint = if key_is_float {
                    IRType::Float
                } else {
                    IRType::Int
                };
                let key_type = emit_expr(index, func, ctx, memory_layout, Some(&index_hint));
                // The dict's declared key type is authoritative, but an empty
                // dict literal has none, so the key expression's own type
                // decides when the container has not been typed yet.
                let key_is_string = matches!(
                    &container_type,
                    IRType::Dict(k, _) if matches!(k.as_ref(), IRType::String | IRType::Bytes)
                ) || matches!(key_type, IRType::String | IRType::Bytes);

                // A string key is an (offset, length) pair but a dict slot holds
                // one word, so the length is dropped here. Without this the pair
                // left an extra value on the stack and the module did not
                // validate; it only showed up once loop variables over a list of
                // strings started being typed as strings.
                crate::compiler::expression::narrow_element_to_word(func, &key_type);

                // Save index / key at its natural width. A float key is an f64 in
                // the second f64 scratch, leaving `temp_local_f64` free for a
                // float value below.
                if key_is_float {
                    func.instruction(&Instruction::LocalSet(ctx.assign_key_f64_local));
                } else {
                    func.instruction(&Instruction::LocalSet(ctx.assign_key_local));
                }

                // Emit value expression, then stash it in a type-appropriate
                // scratch local: a float value is an f64 and must live in the
                // dedicated f64 scratch, not an i32 local. String/bytes values
                // collapse to their offset word (the length on top is dropped).
                // The value takes the container's element width, not its own,
                // or `xs[0] = 3` on a `List[float]` writes an i32 over the low
                // half of the slot and the element reads back wrong (#123).
                let element_type =
                    crate::compiler::expression::collection_element_type(&container_type);
                let what = match &container_type {
                    IRType::Dict(_, _) => "a dict value assignment",
                    _ => "an item assignment",
                };
                let value_type = crate::compiler::expression::emit_collection_element(
                    value,
                    func,
                    ctx,
                    memory_layout,
                    element_type.as_ref(),
                    what,
                );
                let value_is_float = matches!(value_type, IRType::Float);
                if value_is_float {
                    func.instruction(&Instruction::LocalSet(ctx.temp_local_f64));
                } else {
                    if matches!(value_type, IRType::String | IRType::Bytes) {
                        func.instruction(&Instruction::Drop); // length
                    }
                    func.instruction(&Instruction::LocalSet(ctx.temp_local + 2));
                }

                // Everything below is straight-line, so the container and key can
                // move back into the scratch slots the store and search use.
                func.instruction(&Instruction::LocalGet(ctx.assign_container_local));
                func.instruction(&Instruction::LocalSet(ctx.temp_local));
                if key_is_float {
                    func.instruction(&Instruction::LocalGet(ctx.assign_key_f64_local));
                    func.instruction(&Instruction::LocalSet(ctx.temp_local_f64_2));
                } else {
                    func.instruction(&Instruction::LocalGet(ctx.assign_key_local));
                    func.instruction(&Instruction::LocalSet(ctx.temp_local + 1));
                }

                // Push the stashed value (matching its width) onto the stack; the
                // caller has already pushed the destination address.
                let push_value = |func: &mut Function| {
                    if value_is_float {
                        func.instruction(&Instruction::LocalGet(ctx.temp_local_f64));
                        func.instruction(&Instruction::F64Store(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                    } else {
                        func.instruction(&Instruction::LocalGet(ctx.temp_local + 2));
                        func.instruction(&Instruction::I32Store(MemArg {
                            offset: 0,
                            align: 2,
                            memory_index: 0,
                        }));
                    }
                };

                let dict_key_type = match &container_type {
                    IRType::Dict(k, _) if !matches!(k.as_ref(), IRType::Unknown) => {
                        k.as_ref().clone()
                    }
                    _ => key_type.clone(),
                };
                if matches!(container_type, IRType::Dict(_, _)) {
                    if let Some(why) =
                        crate::compiler::equality::hash_unsupported(ctx, &dict_key_type)
                    {
                        ctx.report(format!("{why} cannot be a dict key"));
                    }
                }
                // A dict whose key type was never learned (an empty literal
                // nothing typed where it was made: a module-level `d = {}`
                // filled by a function) reads every key back as an int word,
                // so a str key printed as its address.
                if matches!(&container_type, IRType::Dict(k, _) if matches!(**k, IRType::Unknown))
                    && !matches!(
                        key_type,
                        IRType::Int | IRType::Bool | IRType::None | IRType::Unknown | IRType::Any
                    )
                {
                    ctx.report(format!(
                        "a '{}' key is stored into a dict whose key type was not learned where \
                         it was made, which would read it back as an int. Hint: annotate the \
                         dict where it is made (`d: dict[{}, ...] = {{}}`)",
                        crate::compiler::operators::python_type_name(&key_type),
                        crate::type_to_string(&key_type)
                    ));
                }
                match container_type {
                    IRType::List(_) => {
                        // `xs[-1] = v` means the last element, and an index past
                        // the end is an error rather than a write into whatever
                        // follows the region: normalize and check before
                        // computing the address.
                        crate::compiler::expression::emit_stored_index_check(
                            func,
                            ctx,
                            ctx.temp_local,
                            ctx.temp_local + 1,
                            "list assignment index out of range",
                        );

                        // Address: data + (index * SLOT)
                        func.instruction(&Instruction::LocalGet(ctx.temp_local)); // container_ptr
                        func.instruction(&Instruction::I32Load(MemArg {
                            offset: COLLECTION_DATA as u64,
                            align: 2,
                            memory_index: 0,
                        }));
                        func.instruction(&Instruction::LocalGet(ctx.temp_local + 1)); // index
                        func.instruction(&Instruction::I32Const(COLLECTION_SLOT as i32));
                        func.instruction(&Instruction::I32Mul); // index * SLOT
                        func.instruction(&Instruction::I32Add); // data + index*SLOT

                        // Store the value at its natural width.
                        push_value(func);
                    }
                    IRType::Dict(_, _) => {
                        // The shared insert, so `d[k] = v` and the dict methods
                        // that insert search and grow the same way.
                        let search_key = if key_is_float {
                            IRType::Float
                        } else if key_is_string {
                            IRType::String
                        } else {
                            dict_key_type.clone()
                        };
                        crate::compiler::expression::emit_dict_set(
                            func,
                            ctx,
                            &search_key,
                            value_is_float,
                        );
                    }
                    // Everything else cannot be assigned into. Python raises
                    // TypeError for a tuple or a string ("does not support item
                    // assignment"), and a container whose type codegen cannot
                    // resolve has no layout to write through. Both used to be
                    // silent: the write was dropped on the floor for a string,
                    // and a tuple left the stack unbalanced, so the module
                    // failed validation while the compiler reported success.
                    other => {
                        // A string or bytes container left its length word on
                        // the stack; anything else left nothing.
                        if matches!(other, IRType::String | IRType::Bytes) {
                            func.instruction(&Instruction::Drop);
                        }
                        let what = match other {
                            IRType::String => "'str' object".to_string(),
                            IRType::Bytes => "'bytes' object".to_string(),
                            IRType::Tuple(_) | IRType::VarTuple(_) => "'tuple' object".to_string(),
                            other => format!("a value of type {}", crate::type_to_string(&other)),
                        };
                        ctx.report(format!(
                            "{what} does not support item assignment. \
                             Hint: build a new value instead, or use a list"
                        ));
                    }
                }
            }

            IRStatement::Yield { value } => {
                // Emit the yielded value expression
                if let Some(val) = value {
                    emit_expr(val, func, ctx, memory_layout, None);
                } else {
                    // yield without a value yields None
                    func.instruction(&Instruction::I32Const(0));
                }

                // `ir::generators` lowers every generator body before code
                // generation, so a `yield` here was never part of one.
                func.instruction(&Instruction::Drop);
                ctx.report("'yield' outside a generator function is not supported here");
            }

            IRStatement::ImportModule { module_name, alias } => {
                // Create a variable to hold the imported module
                let var_name = alias.as_ref().unwrap_or(module_name);
                let _local_idx = ctx.add_local(var_name, IRType::Module(module_name.clone()));

                // For now, store a dummy module reference
                // Full implementation would load and execute the module
                func.instruction(&Instruction::I32Const(0));
                func.instruction(&Instruction::LocalSet(_local_idx));
            }

            // Read once per function, before its locals are reserved.
            IRStatement::Global(_) => {}

            // Both are consumed by `finalize::lift_nested_functions` before
            // any other pass runs.
            IRStatement::FunctionDef(_) | IRStatement::Nonlocal(_) => {
                ctx.report("a nested 'def' reached code generation; this is a compiler bug");
            }

            IRStatement::Break => {
                // Branch out of the innermost loop's outer block. The relative
                // depth accounts for any `if`/`try` frames between here and the
                // loop. A `break` outside any loop is invalid Python; the parser
                // rejects it, so emit nothing rather than a malformed branch.
                if let Some(loop_ctx) = ctx.loop_stack.last().copied() {
                    func.instruction(&Instruction::Br(ctx.block_depth - loop_ctx.break_level));
                }
            }

            IRStatement::Continue => {
                // Branch to the end of the innermost loop's continue block, which
                // falls through to the iterator step / back-edge so the next
                // iteration runs.
                if let Some(loop_ctx) = ctx.loop_stack.last().copied() {
                    func.instruction(&Instruction::Br(ctx.block_depth - loop_ctx.continue_level));
                }
            }
        }
    }
}
