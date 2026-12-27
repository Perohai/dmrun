//! Pure-Rust Cranelift hot-proc JIT compiler (`--features jit`).
//!
//! Targets hot, side-effect-free, non-sleeping DM procedures dominated by
//! numeric arithmetic, bitwise math, branches, switches, `for(var/i in a to b)`
//! range loops, `for(var/T in list)` field-scanning loops, scalar math builtins,
//! nullable `Obj`/`List` operations, plain field/coord reads, and read-only
//! type/list predicates.
//!
//! ## Deopt / Bailout Safety Guarantee
//! JIT-compiled procedures never mutate DM heap objects, globals, lists, GC
//! refcounts, or `Frame::slot_locals` prior to returning. On any dynamic guard
//! failure (non-`Num` operand, division/modulo by zero, field IC miss or non-`Num`
//! field, non-plain list, or tick budget exhaustion), the native code returns
//! `JIT_BAILOUT` (`0`), leaving the VM completely unmodified so the bytecode
//! interpreter executes the procedure from `pc = 0` with 100% BYOND 516.1689
//! parity (exact runtime errors, exceptions, operator overloads, and GC).

use std::cell::{RefCell, UnsafeCell};
use std::collections::VecDeque;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::rc::Rc;

use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{
    types, AbiParam, Block, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind,
    Value as ClifVal,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};
use dm::ast::{AssignOp, Expression, Follow, Term};
use dm::objtree::NodeIndex;

use crate::interp::{
    sym, tflags, Frame, Kind, Obj, ObjPage, OwnVars, Place, PointerTarget, TypeDefaults,
    VarLayout, VarStore, Vm,
};
use crate::value::{
    value_num_jit_layout, DmList, EmptyListInitializer, ListCell, ObjId, ProcRef, ResourceFile,
    Value,
};
use crate::vm_code::*;

const _: () = assert!(std::mem::size_of::<Option<Box<ObjPage>>>() == std::mem::size_of::<usize>());
const _: () = assert!(std::mem::size_of::<Option<Box<Obj>>>() == std::mem::size_of::<usize>());
const _: () = assert!(std::mem::size_of::<Rc<VarLayout>>() == std::mem::size_of::<usize>());
const _: () = assert!(std::mem::size_of::<Rc<TypeDefaults>>() == std::mem::size_of::<usize>());
const _: () = assert!(std::mem::size_of::<dm::objtree::NodeIndex>() == 4);
const _: () = assert!(std::mem::size_of::<Kind>() == 1);

const OBJ_PAGE_SHIFT: i64 = 12;
const OBJ_PAGE_MASK: i64 = (1 << 12) - 1;

/// Sentinel `ObjId` value representing `Value::Null` in nullable `ValKind::Obj`.
/// Guaranteed never to collide with a valid `ObjId` (`Vm::alloc` reserves `u32::MAX`).
const NULL_OBJ_ID: u32 = u32::MAX;

const MONO_MODE_EMPTY: u8 = 0;
const MONO_MODE_OWN: u8 = 1;
const MONO_MODE_DEFAULT_NUM: u8 = 2;
const MONO_MODE_DEFAULT_NULL: u8 = 3;

#[repr(C)]
#[derive(Clone, Copy)]
struct JitMonoFieldCache {
    /// Raw `Rc<VarLayout>` handle word (`0` = empty), pinned in `JitCompiled::pinned_layouts`.
    layout_word: usize,
    /// Raw `Rc<TypeDefaults>` handle word (used when `mode == MONO_MODE_DEFAULT_*`),
    /// pinned in `JitCompiled::pinned_defaults`.
    defaults_word: usize,
    /// Byte offset into `obj.vars.own.vals` (`mode == MONO_MODE_OWN`),
    /// `f32::to_bits()` (`mode == MONO_MODE_DEFAULT_NUM`), or `0` (`MONO_MODE_DEFAULT_NULL`).
    val_offset_or_bits: u32,
    /// Expected `obj.ty.index() as u32`.
    ty_idx: u32,
    /// Expected `obj.kind as u8`.
    kind: u8,
    /// `MONO_MODE_*`.
    mode: u8,
    _pad: [u8; 6],
}

impl JitMonoFieldCache {
    const fn empty() -> Self {
        Self {
            layout_word: 0,
            defaults_word: 0,
            val_offset_or_bits: 0,
            ty_idx: 0,
            kind: 0,
            mode: MONO_MODE_EMPTY,
            _pad: [0; 6],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct JitFieldICCache {
    entries: [JitMonoFieldCache; 2],
}

impl JitFieldICCache {
    const fn empty() -> Self {
        Self {
            entries: [JitMonoFieldCache::empty(); 2],
        }
    }
}

const MAX_JIT_SLOTS: usize = 64;
const MAX_JIT_PARAMS: usize = 16;
const MAX_JIT_STACK: usize = 32;
const MAX_JIT_RANGES: usize = 8;
const MAX_JIT_ITERS: usize = 4;
const MAX_JIT_SWITCHES: usize = 8;
const MAX_JIT_SWITCH_TABLE_ARMS: usize = 64;
const MAX_JIT_OPS: usize = 2048;
const MAX_JIT_PROCS_PER_THREAD: usize = 4096;
const MAX_CONSECUTIVE_JIT_BAILOUTS: u8 = 8;

pub(super) const JIT_BAILOUT: i32 = 0;
pub(super) const JIT_OK_NUM: i32 = 1;
pub(super) const JIT_OK_NULL: i32 = 2;
pub(super) const JIT_OK_OBJ: i32 = 3;

const SLOT_KIND_UNUSED: u8 = 0;
const SLOT_KIND_NUM: u8 = 1;
const SLOT_KIND_OBJ: u8 = 2;
const SLOT_KIND_LIST: u8 = 3;

const FIELD_KIND_NONE: u8 = 0;
const FIELD_KIND_NUM: u8 = 1;
const FIELD_KIND_OBJ: u8 = 2;
const FIELD_KIND_LIST: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValKind {
    /// Statically known `Value::Null`. Widens cleanly to `NumOrNull`, `Obj`, or `List` on CFG joins.
    Null,
    /// Unboxed `f32` value paired with `I8` tag (`1 = Num`, `0 = Null`).
    /// Invariant: whenever `tag == 0`, `val == 0.0`.
    NumOrNull,
    /// Nullable live `ObjId(u32)` handle (`I32`), where `NULL_OBJ_ID` (`u32::MAX`) means `Value::Null`.
    Obj,
    /// Nullable live `*const ListCell` pointer (`ptr_ty`), where `0` means `Value::Null`.
    List,
    /// Compile-time constant DM type path (`NodeIndex::index() as u32`).
    Path(u32),
}

#[inline]
fn join_val_kind(a: ValKind, b: ValKind) -> Option<ValKind> {
    if a == b {
        Some(a)
    } else {
        match (a, b) {
            (ValKind::Null, k @ (ValKind::NumOrNull | ValKind::Obj | ValKind::List))
            | (k @ (ValKind::NumOrNull | ValKind::Obj | ValKind::List), ValKind::Null) => Some(k),
            _ => None,
        }
    }
}

/// Discover `(tag_off, num_tag, f32_off, Option<null_tag>)` for inline `VarStore::own` reads.
fn value_num_null_jit_layout() -> Option<(usize, u8, usize, Option<u8>)> {
    static CACHED: std::sync::OnceLock<Option<(usize, u8, usize, Option<u8>)>> =
        std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        let (tag_off, num_tag, f32_off) = value_num_jit_layout()?;
        fn sample_tag(v: Value, fill: u8, off: usize) -> u8 {
            let mut slot = MaybeUninit::<Value>::uninit();
            let ptr = slot.as_mut_ptr().cast::<u8>();
            // SAFETY: `size_of::<Value>() == 16`; prefill raw bytes before writing `v`,
            // read via volatile, then drop `v`.
            unsafe {
                std::ptr::write_bytes(ptr, fill, std::mem::size_of::<Value>());
                std::ptr::write(slot.as_mut_ptr(), v);
                let byte = std::ptr::read_volatile(ptr.add(off));
                std::ptr::drop_in_place(slot.as_mut_ptr());
                byte
            }
        }
        let null_aa = sample_tag(Value::Null, 0xAA, tag_off);
        let null_55 = sample_tag(Value::Null, 0x55, tag_off);
        let null_tag = if null_aa == null_55 && null_aa != num_tag {
            let make_non_null = || {
                vec![
                    Value::Num(0.0),
                    Value::Num(1.25),
                    Value::Text(crate::text::Text::plain("a")),
                    Value::Ref(ObjId(0)),
                    Value::Ref(ObjId(u32::MAX)),
                    Value::DeletedSrc(ObjId(0)),
                    Value::List(ListCell::new_rc(DmList::default())),
                    Value::Path(NodeIndex::new(0)),
                    Value::Resource(ResourceFile::Cached("a".into())),
                    Value::Resource(ResourceFile::Filesystem("a".into())),
                    Value::Icon(ObjId(0)),
                    Value::WorldLog,
                    Value::Global,
                    Value::ProcRef(Rc::new(ProcRef {
                        ty: None,
                        name: "p".into(),
                        global: true,
                        idx: None,
                    })),
                    Value::External(Rc::new(("l".into(), "f".into()))),
                    Value::Pointer(Rc::new(PointerTarget {
                        place: Place::Void,
                        frame: 0,
                    })),
                    Value::LazyEmptyList,
                    Value::EmptyListInitializer(EmptyListInitializer::Literal),
                    Value::EmptyListInitializer(EmptyListInitializer::Constructor),
                ]
            };
            let distinct = make_non_null()
                .into_iter()
                .zip(make_non_null())
                .all(|(v1, v2)| {
                    let t1 = sample_tag(v1, 0xAA, tag_off);
                    let t2 = sample_tag(v2, 0x55, tag_off);
                    t1 == t2 && t1 != null_aa
                });
            distinct.then_some(null_aa)
        } else {
            None
        };
        Some((tag_off, num_tag, f32_off, null_tag))
    })
}

// Move the buffers out during execution so a nested call cannot alias them.
thread_local! {
    static JIT_ITERS: std::cell::Cell<[Vec<u32>; MAX_JIT_ITERS]> =
        const { std::cell::Cell::new([const { Vec::new() }; MAX_JIT_ITERS]) };
}

#[repr(C)]
struct JitCtx {
    vm: *mut Vm,
    cp: *const CProc,
    obj_pages_ptr: *const *const ObjPage,
    obj_pages_len: usize,
    mono_caches_ptr: *mut JitFieldICCache,
    compiled: *const JitCompiled,
    num_args: *const f32,
    num_arg_tags: *const u8,
    obj_args: *const u32,
    list_args: *const *const ListCell,
    iter_ptrs: MaybeUninit<[*const u32; MAX_JIT_ITERS]>,
    iter_lens: MaybeUninit<[u64; MAX_JIT_ITERS]>,
    max_budget: u64,
    budget_used: u64,
    src_obj: u32,
    out_num: f32,
    out_obj: u32,
    // Rust-only storage, never accessed directly by JIT IR.
    iter_storage: Option<[Vec<u32>; MAX_JIT_ITERS]>,
}

type JitEntryFn = unsafe extern "C" fn(*mut JitCtx) -> i32;

struct JitCompiled {
    entry: JitEntryFn,
    param_kinds: [u8; MAX_JIT_PARAMS],
    fixed_params: usize,
    needs_src_obj: bool,
    has_num_params: bool,
    has_obj_params: bool,
    has_list_params: bool,
    has_iters: bool,
    mono_caches: UnsafeCell<Box<[JitFieldICCache]>>,
    pinned_layouts: RefCell<Vec<Rc<VarLayout>>>,
    pinned_defaults: RefCell<Vec<Rc<TypeDefaults>>>,
}

#[inline]
fn is_plain_field_obj(vm: &Vm, obj: &Obj) -> bool {
    obj.kind.is_atom()
        || (obj.kind == Kind::Datum
            && (vm.type_flags.get(obj.ty.index()).copied().unwrap_or(0)
                & (tflags::PIXLOC | tflags::SAVEFILE | tflags::VECTOR | tflags::DM_FILTER))
                == 0)
}

#[inline]
unsafe fn populate_mono_cache(
    ctx: &JitCtx,
    cache_idx: usize,
    obj: &Obj,
    sym: crate::sym::Sym,
    num_or_null: Option<f32>,
) {
    if ctx.mono_caches_ptr.is_null() {
        return;
    }
    let site = &mut *ctx.mono_caches_ptr.add(cache_idx);
    let slot = if site.entries[0].mode == MONO_MODE_EMPTY {
        Some(0)
    } else if site.entries[1].mode == MONO_MODE_EMPTY {
        Some(1)
    } else {
        None
    };
    let Some(slot) = slot else {
        return;
    };
    let layout_word = obj.vars.own.layout_raw_word();
    let ty_idx = obj.ty.index() as u32;
    let kind = obj.kind as u8;
    let dup = slot == 1
        && site.entries[0].layout_word == layout_word
        && site.entries[0].ty_idx == ty_idx
        && site.entries[0].kind == kind;
    if dup {
        return;
    }
    let compiled = &*ctx.compiled;
    let cache = &mut site.entries[slot];
    if let Some(own_slot) = obj.vars.lookup_own_slot(sym) {
        compiled
            .pinned_layouts
            .borrow_mut()
            .push(obj.vars.own.layout().clone());
        cache.layout_word = layout_word;
        cache.defaults_word = 0;
        cache.val_offset_or_bits = (own_slot * std::mem::size_of::<Value>()) as u32;
        cache.ty_idx = ty_idx;
        cache.kind = kind;
        cache.mode = MONO_MODE_OWN;
    } else {
        compiled
            .pinned_layouts
            .borrow_mut()
            .push(obj.vars.own.layout().clone());
        compiled
            .pinned_defaults
            .borrow_mut()
            .push(obj.vars.defaults.clone());
        cache.layout_word = layout_word;
        cache.defaults_word = obj.vars.defaults_raw_word();
        cache.ty_idx = ty_idx;
        cache.kind = kind;
        match num_or_null {
            Some(n) => {
                cache.val_offset_or_bits = n.to_bits();
                cache.mode = MONO_MODE_DEFAULT_NUM;
            }
            None => {
                cache.val_offset_or_bits = 0;
                cache.mode = MONO_MODE_DEFAULT_NULL;
            }
        }
    }
}

#[inline]
fn live_list_ptr(vm: &Vm, list: &Rc<ListCell>) -> Option<*const ListCell> {
    if !list.is_atom_view() {
        return Some(Rc::as_ptr(list));
    }
    let borrowed = list.try_borrow().ok()?;
    if borrowed.view_owner().is_some_and(|id| vm.obj(id).is_none()) {
        Some(std::ptr::null())
    } else {
        Some(Rc::as_ptr(list))
    }
}

// ---------------------------------------------------------------------------
// Extern "C" runtime helpers called from Cranelift native code
// ---------------------------------------------------------------------------

/// Slow path for `FieldIC`-backed numeric/null reads. Returns `1` (Num), `2` (Null), or `0` (bail).
unsafe extern "C" fn jit_read_num_field(
    ctx: *mut JitCtx,
    obj_id: u32,
    ic_idx: u32,
    out_num: *mut f32,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    if !is_plain_field_obj(vm, obj) {
        return 0;
    }
    let (name, flags) = cp.field_ics.read(ic_idx as usize, |ic| (ic.sym, ic.flags));
    if (flags & FIELD_IC_PLAIN_READ) == 0 {
        return 0;
    }
    let Some(val) = obj.vars.get_sym(name) else {
        return 0;
    };
    match val {
        Value::Num(n) => {
            *out_num = *n;
            populate_mono_cache(ctx, ic_idx as usize, obj, name, Some(*n));
            1
        }
        Value::Null => {
            *out_num = 0.0;
            populate_mono_cache(ctx, ic_idx as usize, obj, name, None);
            2
        }
        _ => 0,
    }
}

/// Slow path for `Op::LoadInstanceVar` numeric/null reads with 2-way `JitFieldICCache` population.
/// Returns `1` (Num), `2` (Null), or `0` (bail).
unsafe extern "C" fn jit_read_instance_num(
    ctx: *mut JitCtx,
    obj_id: u32,
    sym_idx: u32,
    cache_idx: u32,
    out_num: *mut f32,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    if !is_plain_field_obj(vm, obj) {
        return 0;
    }
    let sym = cp.syms[sym_idx as usize].0;
    if crate::vm_exec::is_special_field_sym(sym) || vm.static_member_names.contains(&sym) {
        return 0;
    }
    let Some(val) = obj.vars.get_sym(sym) else {
        return 0;
    };
    match val {
        Value::Num(n) => {
            *out_num = *n;
            populate_mono_cache(ctx, cache_idx as usize, obj, sym, Some(*n));
            1
        }
        Value::Null => {
            *out_num = 0.0;
            populate_mono_cache(ctx, cache_idx as usize, obj, sym, None);
            2
        }
        _ => 0,
    }
}

/// Slow path for `x`/`y`/`z` coordinate reads (`coord_idx`: 0 = x, 1 = y, 2 = z).
/// Returns `1` (Num), `2` (Null — e.g. empty Area), or `0` (bail).
unsafe extern "C" fn jit_read_coord_field(
    ctx: *mut JitCtx,
    obj_id: u32,
    coord_idx: u32,
    out_num: *mut f32,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    if obj.kind.is_atom() {
        let (x, y, z) = match obj.kind {
            Kind::Turf => obj.xyz,
            Kind::Area => {
                let xyz = vm.atom_var_coords(ObjId(obj_id));
                if xyz.2 == 0 {
                    *out_num = 0.0;
                    return 2;
                }
                xyz
            }
            _ => obj
                .loc
                .and_then(|loc| vm.obj(loc))
                .filter(|lo| lo.kind == Kind::Turf)
                .map(|lo| lo.xyz)
                .unwrap_or((0, 0, 0)),
        };
        let c = match coord_idx {
            0 => x,
            1 => y,
            _ => z,
        };
        *out_num = c as f32;
        return 1;
    }
    if obj.kind == Kind::Datum && is_plain_field_obj(vm, obj) {
        let s = match coord_idx {
            0 => sym::X,
            1 => sym::Y,
            _ => sym::Z,
        };
        if let Some(val) = obj.vars.get_sym(s) {
            return match val {
                Value::Num(n) => {
                    *out_num = *n;
                    1
                }
                Value::Null => {
                    *out_num = 0.0;
                    2
                }
                _ => 0,
            };
        }
    }
    0
}

/// Read an `Obj`-typed (or `Null`) field via `FieldIC` (supports plain fields and `sym::LOC`).
/// Returns `1` (ok, `out_obj` = live id or `NULL_OBJ_ID`), or `0` (bail).
unsafe extern "C" fn jit_read_obj_field(
    ctx: *mut JitCtx,
    obj_id: u32,
    ic_idx: u32,
    out_obj: *mut u32,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    let (name, flags) = cp.field_ics.read(ic_idx as usize, |ic| (ic.sym, ic.flags));
    if name == sym::LOC {
        if vm.static_member_names.contains(&sym::LOC) {
            return 0;
        }
        if obj.kind.is_atom() {
            let target = match obj.loc {
                Some(l) if l.0 == NULL_OBJ_ID => return 0,
                Some(l) if vm.obj(l).is_some() => l.0,
                _ => NULL_OBJ_ID,
            };
            *out_obj = target;
            return 1;
        }
        if obj.kind == Kind::Datum && is_plain_field_obj(vm, obj) {
            if let Some(v) = obj.vars.get_sym(sym::LOC) {
                return match v {
                    Value::Null => {
                        *out_obj = NULL_OBJ_ID;
                        1
                    }
                    Value::Ref(id) => {
                        if id.0 == NULL_OBJ_ID {
                            return 0;
                        }
                        *out_obj = if vm.obj(*id).is_some() {
                            id.0
                        } else {
                            NULL_OBJ_ID
                        };
                        1
                    }
                    _ => 0,
                };
            }
            let target = match obj.loc {
                Some(l) if l.0 == NULL_OBJ_ID => return 0,
                Some(l) if vm.obj(l).is_some() => l.0,
                _ => NULL_OBJ_ID,
            };
            *out_obj = target;
            return 1;
        }
        return 0;
    }
    if (flags & FIELD_IC_PLAIN_READ) == 0 || !is_plain_field_obj(vm, obj) {
        return 0;
    }
    let Some(val) = obj.vars.get_sym(name) else {
        return 0;
    };
    match val {
        Value::Null => {
            *out_obj = NULL_OBJ_ID;
            1
        }
        Value::Ref(id) => {
            if id.0 == NULL_OBJ_ID {
                return 0;
            }
            *out_obj = if vm.obj(*id).is_some() {
                id.0
            } else {
                NULL_OBJ_ID
            };
            1
        }
        _ => 0,
    }
}

/// Read an `Obj`-typed (or `Null`) plain instance variable (`Op::LoadInstanceVar`).
unsafe extern "C" fn jit_read_instance_obj(
    ctx: *mut JitCtx,
    obj_id: u32,
    sym_idx: u32,
    out_obj: *mut u32,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    if !is_plain_field_obj(vm, obj) {
        return 0;
    }
    let sym = cp.syms[sym_idx as usize].0;
    if crate::vm_exec::is_special_field_sym(sym) || vm.static_member_names.contains(&sym) {
        return 0;
    }
    let Some(val) = obj.vars.get_sym(sym) else {
        return 0;
    };
    match val {
        Value::Null => {
            *out_obj = NULL_OBJ_ID;
            1
        }
        Value::Ref(id) => {
            if id.0 == NULL_OBJ_ID {
                return 0;
            }
            *out_obj = if vm.obj(*id).is_some() {
                id.0
            } else {
                NULL_OBJ_ID
            };
            1
        }
        _ => 0,
    }
}

/// Read a `List`-typed (or `Null`) plain field via `FieldIC`.
unsafe extern "C" fn jit_read_list_field(
    ctx: *mut JitCtx,
    obj_id: u32,
    ic_idx: u32,
    out_list: *mut *const ListCell,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    if !is_plain_field_obj(vm, obj) {
        return 0;
    }
    let (name, flags) = cp.field_ics.read(ic_idx as usize, |ic| (ic.sym, ic.flags));
    if (flags & FIELD_IC_PLAIN_READ) == 0 {
        return 0;
    }
    let Some(val) = obj.vars.get_sym(name) else {
        return 0;
    };
    match val {
        Value::Null => {
            *out_list = std::ptr::null();
            1
        }
        Value::List(rc) => {
            let Some(ptr) = live_list_ptr(vm, rc) else {
                return 0;
            };
            *out_list = ptr;
            1
        }
        _ => 0,
    }
}

/// Read a `List`-typed (or `Null`) plain instance var (`Op::LoadInstanceVar`).
unsafe extern "C" fn jit_read_instance_list(
    ctx: *mut JitCtx,
    obj_id: u32,
    sym_idx: u32,
    out_list: *mut *const ListCell,
) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let Some(obj) = vm.obj(ObjId(obj_id)) else {
        return 0;
    };
    if !is_plain_field_obj(vm, obj) {
        return 0;
    }
    let sym = cp.syms[sym_idx as usize].0;
    if crate::vm_exec::is_special_field_sym(sym) || vm.static_member_names.contains(&sym) {
        return 0;
    }
    let Some(val) = obj.vars.get_sym(sym) else {
        return 0;
    };
    match val {
        Value::Null => {
            *out_list = std::ptr::null();
            1
        }
        Value::List(rc) => {
            let Some(ptr) = live_list_ptr(vm, rc) else {
                return 0;
            };
            *out_list = ptr;
            1
        }
        _ => 0,
    }
}

unsafe extern "C" fn jit_read_global_num(
    ctx: *mut JitCtx,
    sym_idx: u32,
    out_num: *mut f32,
) -> i32 {
    let ctx = &*ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let sym = cp.syms[sym_idx as usize].0;
    match vm.globals.get(&sym) {
        Some(Value::Num(n)) => {
            *out_num = *n;
            1
        }
        Some(Value::Null) => 2,
        _ => 0,
    }
}

unsafe extern "C" fn jit_iter_start(
    ctx: *mut JitCtx,
    list_ptr: *const ListCell,
    spec_idx: u32,
    depth: u32,
) -> i32 {
    let depth = depth as usize;
    if depth >= MAX_JIT_ITERS {
        return 0;
    }
    let ctx = &mut *ctx;
    let vm = &*ctx.vm;
    let cp = &*ctx.cp;
    let spec = &cp.iter_lists[spec_idx as usize];
    if !spec.has_in_list {
        return 0;
    }
    if list_ptr.is_null() {
        ctx.iter_ptrs.as_mut_ptr().cast::<*const u32>().add(depth).write(std::ptr::null());
        ctx.iter_lens.as_mut_ptr().cast::<u64>().add(depth).write(0);
        return 1;
    }
    let Ok(borrowed) = (*list_ptr).try_borrow() else {
        return 0;
    };
    if borrowed.contents_of().is_some()
        || borrowed.args_of().is_some()
        || borrowed.has_index_hooks()
        || !borrowed.is_plain()
    {
        return 0;
    }
    let Some(storage) = ctx.iter_storage.as_mut() else {
        return 0;
    };
    let buf = &mut storage[depth];
    buf.clear();
    let filter_ty = spec.filter_ty;
    let input_type = spec.input_type;
    buf.reserve(borrowed.items.len());
    if input_type.is_none() {
        if let Some(ty) = filter_ty {
            for item in &borrowed.items {
                if let Value::Ref(id) = item {
                    if id.0 == NULL_OBJ_ID {
                        return 0;
                    }
                    if let Some(o) = vm.obj(*id) {
                        if o.kind != Kind::Appearance
                            && vm.ty_dm_filter != Some(o.ty)
                            && (o.ty == ty || vm.is_subtype(o.ty, ty))
                        {
                            buf.push(id.0);
                        }
                    }
                }
            }
        } else {
            for item in &borrowed.items {
                match item {
                    Value::Ref(id) if id.0 != NULL_OBJ_ID && vm.obj(*id).is_some() => {
                        buf.push(id.0)
                    }
                    _ => return 0,
                }
            }
        }
    } else {
        for item in &borrowed.items {
            if let Some(ty) = filter_ty {
                if !vm.istype(item, ty) {
                    continue;
                }
            }
            if let Some(it) = input_type {
                if !vm.matches_input_type(item, it) {
                    continue;
                }
            }
            match item {
                Value::Ref(id) if id.0 != NULL_OBJ_ID && vm.obj(*id).is_some() => buf.push(id.0),
                _ => return 0,
            }
        }
    }
    ctx.iter_ptrs.as_mut_ptr().cast::<*const u32>().add(depth).write(buf.as_ptr());
    ctx.iter_lens.as_mut_ptr().cast::<u64>().add(depth).write(buf.len() as u64);
    1
}

/// Plain list numeric/null index read (`L[idx]`). Returns `1` (Num), `2` (Null), or `0` (bail).
unsafe extern "C" fn jit_list_get_num(
    list_ptr: *const ListCell,
    idx: f32,
    out_num: *mut f32,
) -> i32 {
    if list_ptr.is_null() {
        return 0;
    }
    let Ok(borrowed) = (*list_ptr).try_borrow() else {
        return 0;
    };
    if !borrowed.is_plain() || !(idx >= 1.0) {
        return 0;
    }
    let i = idx as usize;
    if i == 0 || i > borrowed.items.len() {
        return 0;
    }
    match borrowed.items[i - 1] {
        Value::Num(n) => {
            *out_num = n;
            1
        }
        Value::Null => {
            *out_num = 0.0;
            2
        }
        _ => 0,
    }
}

/// Plain list `Obj`/null index read (`L[idx]`). Returns `1` (ok) or `0` (bail).
unsafe extern "C" fn jit_list_get_obj(
    ctx: *mut JitCtx,
    list_ptr: *const ListCell,
    idx: f32,
    out_obj: *mut u32,
) -> i32 {
    if list_ptr.is_null() {
        return 0;
    }
    let Ok(borrowed) = (*list_ptr).try_borrow() else {
        return 0;
    };
    if !borrowed.is_plain() || !(idx >= 1.0) {
        return 0;
    }
    let i = idx as usize;
    if i == 0 || i > borrowed.items.len() {
        return 0;
    }
    let vm = &*(*ctx).vm;
    match borrowed.items[i - 1] {
        Value::Null => {
            *out_obj = NULL_OBJ_ID;
            1
        }
        Value::Ref(id) => {
            if id.0 == NULL_OBJ_ID {
                return 0;
            }
            *out_obj = if vm.obj(id).is_some() {
                id.0
            } else {
                NULL_OBJ_ID
            };
            1
        }
        _ => 0,
    }
}

/// `L.len` field read on a plain list. Null list bails so DM raises `"Cannot read null.len"`.
unsafe extern "C" fn jit_list_len(list_ptr: *const ListCell, out_num: *mut f32) -> i32 {
    if list_ptr.is_null() {
        return 0;
    }
    let Ok(borrowed) = (*list_ptr).try_borrow() else {
        return 0;
    };
    if !borrowed.is_plain() {
        return 0;
    }
    *out_num = borrowed.items.len() as f32;
    1
}

/// `length(L)` builtin on a nullable list. `length(null) == 0`. Supports plain lists and alists.
unsafe extern "C" fn jit_length_list(list_ptr: *const ListCell, out_num: *mut f32) -> i32 {
    if list_ptr.is_null() {
        *out_num = 0.0;
        return 1;
    }
    let Ok(borrowed) = (*list_ptr).try_borrow() else {
        return 0;
    };
    if borrowed.has_index_hooks() {
        return 0;
    }
    *out_num = borrowed.items.len() as f32;
    1
}

/// `length(obj)` guard: returns `1` (result `0.0`) for non-vector objects, `0` (bail) for `/vector`.
unsafe extern "C" fn jit_length_obj_ok(ctx: *mut JitCtx, obj_id: u32) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 1;
    }
    let vm = &*(*ctx).vm;
    match vm.obj(ObjId(obj_id)) {
        Some(obj) if vm.has_type_flag(obj.ty, tflags::VECTOR) => 0,
        _ => 1,
    }
}

/// `values_sum(L)` builtin on a nullable list (plain list or alist). `values_sum(null) == 0`.
unsafe extern "C" fn jit_values_sum(list_ptr: *const ListCell, out_num: *mut f32) -> i32 {
    if list_ptr.is_null() {
        *out_num = 0.0;
        return 1;
    }
    {
        let Ok(borrowed) = (*list_ptr).try_borrow() else {
            return 0;
        };
        if borrowed.has_index_hooks() {
            return 0;
        }
    }
    // SAFETY: `list_ptr` comes from a live `Rc<ListCell>` held by the caller/heap for the
    // duration of this read-only JIT call. `ManuallyDrop` ensures the strong count is neither
    // incremented nor decremented, and `try_borrow()` above guaranteed no active RefMut borrow.
    let fake_val = ManuallyDrop::new(Value::List(Rc::from_raw(list_ptr)));
    *out_num = fake_val.values_sum();
    1
}

/// Slow fallback for `Kind` lookup (e.g., `test_high_objs`). Returns `Kind as i32` or `-1`.
unsafe extern "C" fn jit_obj_kind(ctx: *mut JitCtx, obj_id: u32) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return -1;
    }
    let vm = &*(*ctx).vm;
    vm.obj(ObjId(obj_id)).map_or(-1, |o| o.kind as i32)
}

/// `istype(obj, /path)` subtype check matching `Vm::istype` (excludes Appearance and `/dm_filter`).
unsafe extern "C" fn jit_istype_obj(ctx: *mut JitCtx, obj_id: u32, expected_ty: u32) -> i32 {
    if obj_id == NULL_OBJ_ID {
        return 0;
    }
    let vm = &*(*ctx).vm;
    let target = NodeIndex::new(expected_ty as usize);
    vm.reflected_type(ObjId(obj_id))
        .is_some_and(|ty| vm.is_subtype(ty, target)) as i32
}

/// `istype(obj, target_obj)` matching `Vm::istype_against`.
unsafe extern "C" fn jit_istype_obj_obj(ctx: *mut JitCtx, obj_id: u32, target_id: u32) -> i32 {
    if obj_id == NULL_OBJ_ID || target_id == NULL_OBJ_ID {
        return 0;
    }
    let vm = &*(*ctx).vm;
    let Some(target) = vm.obj(ObjId(target_id)) else {
        return 0;
    };
    vm.istype(&Value::Ref(ObjId(obj_id)), target.ty) as i32
}

/// `istype(list, /path)` matching `Vm::istype` for `/list` vs `/alist` vs filters.
/// Returns `0` (false), `1` (true), or `-1` (bail on borrow conflict).
unsafe extern "C" fn jit_istype_list(
    ctx: *mut JitCtx,
    list_ptr: *const ListCell,
    expected_ty: u32,
) -> i32 {
    if list_ptr.is_null() {
        return 0;
    }
    let Ok(borrowed) = (*list_ptr).try_borrow() else {
        return -1;
    };
    let vm = &*(*ctx).vm;
    match vm.type_path(NodeIndex::new(expected_ty as usize)) {
        "/list" => (!borrowed.alist && borrowed.filters_of().is_none()) as i32,
        "/alist" => borrowed.alist as i32,
        _ => 0,
    }
}

/// `Obj ~= Obj` / `Obj ~= Null` / `Null ~= Obj` matching `Vm::binop(Equiv)` + `Vm::equiv`.
/// Returns `1` (equiv), `0` (not equiv), or `-1` (bail when LHS has `operator~=`/`~!`/`<=>`).
unsafe extern "C" fn jit_equiv_obj(ctx: *mut JitCtx, id_a: u32, id_b: u32) -> i32 {
    let vm = &*(*ctx).vm;
    let va = if id_a == NULL_OBJ_ID || vm.obj(ObjId(id_a)).is_none() {
        Value::Null
    } else {
        Value::Ref(ObjId(id_a))
    };
    let vb = if id_b == NULL_OBJ_ID || vm.obj(ObjId(id_b)).is_none() {
        Value::Null
    } else {
        Value::Ref(ObjId(id_b))
    };
    if matches!(va, Value::Ref(_))
        && (vm.overload(&va, "operator~=")
            || vm.overload(&va, "operator~!")
            || vm.overload(&va, "operator<=>"))
    {
        return -1;
    }
    vm.equiv(&va, &vb) as i32
}

unsafe extern "C" fn jit_fmodf(a: f32, b: f32) -> f32 {
    a % b
}

unsafe extern "C" fn jit_powf(a: f32, b: f32) -> f32 {
    a.powf(b)
}

unsafe extern "C" fn jit_clamp(v: f32, first: f32, second: f32) -> f32 {
    crate::natives::math::clamp_number(v, first, second)
}

unsafe extern "C" fn jit_sin(deg: f32) -> f32 {
    crate::natives::math::deg_sin_cos(deg).0
}

unsafe extern "C" fn jit_cos(deg: f32) -> f32 {
    crate::natives::math::deg_sin_cos(deg).1
}

unsafe extern "C" fn jit_tan(deg: f32) -> f32 {
    crate::natives::math::dm_tan(deg)
}

unsafe extern "C" fn jit_arctan1(x: f32) -> f32 {
    crate::natives::math::dm_arctan(x)
}

unsafe extern "C" fn jit_arctan2(x: f32, y: f32) -> f32 {
    crate::natives::math::dm_arctan2(x, y)
}

unsafe extern "C" fn jit_log1(x: f32, out: *mut f32) -> i32 {
    if x <= 0.0 {
        return 0;
    }
    *out = x.ln();
    1
}

unsafe extern "C" fn jit_log2(base: f32, x: f32, out: *mut f32) -> i32 {
    if base <= 0.0 || base == 1.0 || x <= 0.0 {
        return 0;
    }
    *out = x.ln() / base.ln();
    1
}

unsafe extern "C" fn jit_assign_shl(a: f32, b: f32) -> f32 {
    dm::bits::assign_shl(a, b)
}

unsafe extern "C" fn jit_assign_shr(a: f32, b: f32) -> f32 {
    dm::bits::assign_shr(a, b)
}

// ---------------------------------------------------------------------------
// Thread-local Cranelift JIT engine
// ---------------------------------------------------------------------------

struct HelperIds {
    read_num_field: FuncId,
    read_instance_num: FuncId,
    read_coord_field: FuncId,
    read_obj_field: FuncId,
    read_instance_obj: FuncId,
    read_list_field: FuncId,
    read_instance_list: FuncId,
    read_global_num: FuncId,
    iter_start: FuncId,
    list_get_num: FuncId,
    list_get_obj: FuncId,
    list_len: FuncId,
    length_list: FuncId,
    length_obj_ok: FuncId,
    values_sum: FuncId,
    obj_kind: FuncId,
    istype_obj: FuncId,
    istype_obj_obj: FuncId,
    istype_list: FuncId,
    equiv_obj: FuncId,
    fmodf: FuncId,
    powf: FuncId,
    clamp: FuncId,
    sin: FuncId,
    cos: FuncId,
    tan: FuncId,
    arctan1: FuncId,
    arctan2: FuncId,
    log1: FuncId,
    log2: FuncId,
    assign_shl: FuncId,
    assign_shr: FuncId,
}

struct JitEngine {
    module: JITModule,
    fbx: FunctionBuilderContext,
    helpers: HelperIds,
    next_id: u64,
    compiled: Vec<Box<JitCompiled>>,
}

impl JitEngine {
    fn new() -> Option<Self> {
        let mut flag_builder = settings::builder();
        flag_builder.set("opt_level", "speed").ok()?;
        flag_builder.set("use_colocated_libcalls", "false").ok()?;
        let is_pic = if cfg!(target_arch = "x86_64") {
            "true"
        } else {
            "false"
        };
        flag_builder.set("is_pic", is_pic).ok()?;
        let isa_builder = cranelift_native::builder().ok()?;
        let isa = isa_builder
            .finish(settings::Flags::new(flag_builder))
            .ok()?;
        let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        builder.symbol("dmrun_jit_read_num_field", jit_read_num_field as *const u8);
        builder.symbol("dmrun_jit_read_instance_num", jit_read_instance_num as *const u8);
        builder.symbol("dmrun_jit_read_coord_field", jit_read_coord_field as *const u8);
        builder.symbol("dmrun_jit_read_obj_field", jit_read_obj_field as *const u8);
        builder.symbol("dmrun_jit_read_instance_obj", jit_read_instance_obj as *const u8);
        builder.symbol("dmrun_jit_read_list_field", jit_read_list_field as *const u8);
        builder.symbol("dmrun_jit_read_instance_list", jit_read_instance_list as *const u8);
        builder.symbol("dmrun_jit_read_global_num", jit_read_global_num as *const u8);
        builder.symbol("dmrun_jit_iter_start", jit_iter_start as *const u8);
        builder.symbol("dmrun_jit_list_get_num", jit_list_get_num as *const u8);
        builder.symbol("dmrun_jit_list_get_obj", jit_list_get_obj as *const u8);
        builder.symbol("dmrun_jit_list_len", jit_list_len as *const u8);
        builder.symbol("dmrun_jit_length_list", jit_length_list as *const u8);
        builder.symbol("dmrun_jit_length_obj_ok", jit_length_obj_ok as *const u8);
        builder.symbol("dmrun_jit_values_sum", jit_values_sum as *const u8);
        builder.symbol("dmrun_jit_obj_kind", jit_obj_kind as *const u8);
        builder.symbol("dmrun_jit_istype_obj", jit_istype_obj as *const u8);
        builder.symbol("dmrun_jit_istype_obj_obj", jit_istype_obj_obj as *const u8);
        builder.symbol("dmrun_jit_istype_list", jit_istype_list as *const u8);
        builder.symbol("dmrun_jit_equiv_obj", jit_equiv_obj as *const u8);
        builder.symbol("dmrun_jit_fmodf", jit_fmodf as *const u8);
        builder.symbol("dmrun_jit_powf", jit_powf as *const u8);
        builder.symbol("dmrun_jit_clamp", jit_clamp as *const u8);
        builder.symbol("dmrun_jit_sin", jit_sin as *const u8);
        builder.symbol("dmrun_jit_cos", jit_cos as *const u8);
        builder.symbol("dmrun_jit_tan", jit_tan as *const u8);
        builder.symbol("dmrun_jit_arctan1", jit_arctan1 as *const u8);
        builder.symbol("dmrun_jit_arctan2", jit_arctan2 as *const u8);
        builder.symbol("dmrun_jit_log1", jit_log1 as *const u8);
        builder.symbol("dmrun_jit_log2", jit_log2 as *const u8);
        builder.symbol("dmrun_jit_assign_shl", jit_assign_shl as *const u8);
        builder.symbol("dmrun_jit_assign_shr", jit_assign_shr as *const u8);
        let mut module = JITModule::new(builder);
        let ptr_ty = module.target_config().pointer_type();

        let decl = |module: &mut JITModule,
                    name: &str,
                    params: &[types::Type],
                    ret: types::Type|
         -> Option<FuncId> {
            let mut sig = module.make_signature();
            for &p in params {
                sig.params.push(AbiParam::new(p));
            }
            sig.returns.push(AbiParam::new(ret));
            module.declare_function(name, Linkage::Import, &sig).ok()
        };

        let helpers = HelperIds {
            read_num_field: decl(
                &mut module,
                "dmrun_jit_read_num_field",
                &[ptr_ty, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_instance_num: decl(
                &mut module,
                "dmrun_jit_read_instance_num",
                &[ptr_ty, types::I32, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_coord_field: decl(
                &mut module,
                "dmrun_jit_read_coord_field",
                &[ptr_ty, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_obj_field: decl(
                &mut module,
                "dmrun_jit_read_obj_field",
                &[ptr_ty, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_instance_obj: decl(
                &mut module,
                "dmrun_jit_read_instance_obj",
                &[ptr_ty, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_list_field: decl(
                &mut module,
                "dmrun_jit_read_list_field",
                &[ptr_ty, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_instance_list: decl(
                &mut module,
                "dmrun_jit_read_instance_list",
                &[ptr_ty, types::I32, types::I32, ptr_ty],
                types::I32,
            )?,
            read_global_num: decl(
                &mut module,
                "dmrun_jit_read_global_num",
                &[ptr_ty, types::I32, ptr_ty],
                types::I32,
            )?,
            iter_start: decl(
                &mut module,
                "dmrun_jit_iter_start",
                &[ptr_ty, ptr_ty, types::I32, types::I32],
                types::I32,
            )?,
            list_get_num: decl(
                &mut module,
                "dmrun_jit_list_get_num",
                &[ptr_ty, types::F32, ptr_ty],
                types::I32,
            )?,
            list_get_obj: decl(
                &mut module,
                "dmrun_jit_list_get_obj",
                &[ptr_ty, ptr_ty, types::F32, ptr_ty],
                types::I32,
            )?,
            list_len: decl(
                &mut module,
                "dmrun_jit_list_len",
                &[ptr_ty, ptr_ty],
                types::I32,
            )?,
            length_list: decl(
                &mut module,
                "dmrun_jit_length_list",
                &[ptr_ty, ptr_ty],
                types::I32,
            )?,
            length_obj_ok: decl(
                &mut module,
                "dmrun_jit_length_obj_ok",
                &[ptr_ty, types::I32],
                types::I32,
            )?,
            values_sum: decl(
                &mut module,
                "dmrun_jit_values_sum",
                &[ptr_ty, ptr_ty],
                types::I32,
            )?,
            obj_kind: decl(
                &mut module,
                "dmrun_jit_obj_kind",
                &[ptr_ty, types::I32],
                types::I32,
            )?,
            istype_obj: decl(
                &mut module,
                "dmrun_jit_istype_obj",
                &[ptr_ty, types::I32, types::I32],
                types::I32,
            )?,
            istype_obj_obj: decl(
                &mut module,
                "dmrun_jit_istype_obj_obj",
                &[ptr_ty, types::I32, types::I32],
                types::I32,
            )?,
            istype_list: decl(
                &mut module,
                "dmrun_jit_istype_list",
                &[ptr_ty, ptr_ty, types::I32],
                types::I32,
            )?,
            equiv_obj: decl(
                &mut module,
                "dmrun_jit_equiv_obj",
                &[ptr_ty, types::I32, types::I32],
                types::I32,
            )?,
            fmodf: decl(
                &mut module,
                "dmrun_jit_fmodf",
                &[types::F32, types::F32],
                types::F32,
            )?,
            powf: decl(
                &mut module,
                "dmrun_jit_powf",
                &[types::F32, types::F32],
                types::F32,
            )?,
            clamp: decl(
                &mut module,
                "dmrun_jit_clamp",
                &[types::F32, types::F32, types::F32],
                types::F32,
            )?,
            sin: decl(&mut module, "dmrun_jit_sin", &[types::F32], types::F32)?,
            cos: decl(&mut module, "dmrun_jit_cos", &[types::F32], types::F32)?,
            tan: decl(&mut module, "dmrun_jit_tan", &[types::F32], types::F32)?,
            arctan1: decl(&mut module, "dmrun_jit_arctan1", &[types::F32], types::F32)?,
            arctan2: decl(
                &mut module,
                "dmrun_jit_arctan2",
                &[types::F32, types::F32],
                types::F32,
            )?,
            log1: decl(
                &mut module,
                "dmrun_jit_log1",
                &[types::F32, ptr_ty],
                types::I32,
            )?,
            log2: decl(
                &mut module,
                "dmrun_jit_log2",
                &[types::F32, types::F32, ptr_ty],
                types::I32,
            )?,
            assign_shl: decl(
                &mut module,
                "dmrun_jit_assign_shl",
                &[types::F32, types::F32],
                types::F32,
            )?,
            assign_shr: decl(
                &mut module,
                "dmrun_jit_assign_shr",
                &[types::F32, types::F32],
                types::F32,
            )?,
        };

        Some(Self {
            module,
            fbx: FunctionBuilderContext::new(),
            helpers,
            next_id: 0,
            compiled: Vec::new(),
        })
    }
}

thread_local! {
    static JIT_ENGINE: RefCell<Option<Option<JitEngine>>> = const { RefCell::new(None) };
}

// ---------------------------------------------------------------------------
// Static Bytecode Analysis & Abstract Stack/Type Verification
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct PcState {
    stack: Vec<ValKind>,
    switch_stack: Vec<ValKind>,
    range_depth: usize,
    iter_depth: usize,
}

struct AnalyzedProc {
    slot_kinds: Vec<u8>,
    param_kinds: [u8; MAX_JIT_PARAMS],
    /// Output kind (`FIELD_KIND_*`) for each field/index-reading PC.
    field_kinds: Vec<u8>,
    /// Cache slot index inside `JitCompiled::mono_caches` for numeric `LoadInstanceVar` PCs.
    inst_cache_slots: Vec<u32>,
    total_mono_caches: usize,
    /// Statically resolved declared type for each `Op::IsTypeDeclared` PC (`Some(ty)` or `None`).
    declared_types: Vec<Option<Option<NodeIndex>>>,
    needs_src_obj: bool,
    max_stack: usize,
    max_ranges: usize,
    max_iters: usize,
    max_switches: usize,
    leaders: Vec<bool>,
    entry_states: Vec<Option<PcState>>,
}

fn is_operator_dot_src(name: &str) -> bool {
    matches!(
        name,
        "operator+="
            | "operator-="
            | "operator*="
            | "operator/="
            | "operator%="
            | "operator%%="
            | "operator|="
            | "operator&="
            | "operator^="
            | "operator<<="
            | "operator>>="
            | "operator:="
            | "operator++"
            | "operator--"
    )
}

/// Normalize quickened / root-keeping opcodes back to their canonical semantic form for analysis.
#[inline]
fn canonical_op(op: Op) -> Op {
    match op {
        Op::AddNum => Op::Add,
        Op::SubNum => Op::Sub,
        Op::MulNum => Op::Mul,
        Op::DivNum => Op::Div,
        Op::ModNum => Op::Mod,
        Op::BitAndNum => Op::BitAnd,
        Op::BitOrNum => Op::BitOr,
        Op::BitXorNum => Op::BitXor,
        Op::SlotAddNumFast(s) => Op::SlotAddNum(s),
        Op::SlotSubNumFast(s) => Op::SlotSubNum(s),
        Op::SlotAddConstNum(s, k) => Op::SlotAddConst(s, k),
        Op::IncrSlotPopNum(s, d) => Op::IncrSlotPop(s, d),
        Op::LtNumJump(t) => Op::JumpIfNotLess(t),
        Op::LeNumJump(t) => Op::JumpIfNotLessEq(t),
        Op::GtNumJump(t) => Op::JumpIfNotGreater(t),
        Op::GeNumJump(t) => Op::JumpIfNotGreaterEq(t),
        Op::EqNumJump(t) => Op::JumpIfEq(t),
        Op::NeNumJump(t) => Op::JumpIfNotEq(t),
        Op::GetFieldNumIC(ic) | Op::GetFieldRoot(ic) => Op::GetField(ic),
        Op::LoadSlotFieldNumIC(s, ic) => Op::LoadSlotField(s, ic),
        Op::AddSlotFieldNumIC(s, ic) => Op::AddSlotField(s, ic),
        Op::LoadSelfFieldNumIC(ic) => Op::LoadSelfField(ic),
        Op::StoreSelfFieldNumIC(ic) => Op::StoreSelfField(ic),
        Op::SetFieldPopNumIC(ic) => Op::SetFieldPop(ic),
        Op::SelfFieldCompoundPopNumIC(ic, aop) => Op::SelfFieldCompoundPop(ic, aop),
        Op::FieldCompoundNumIC(packed) => Op::FieldCompound(packed),
        other => other,
    }
}

#[inline]
fn coord_index_for_sym(s: crate::sym::Sym) -> Option<u32> {
    match s {
        sym::X => Some(0),
        sym::Y => Some(1),
        sym::Z => Some(2),
        _ => None,
    }
}

#[inline]
fn is_list_type_path(vm: &Vm, ty: NodeIndex) -> bool {
    matches!(vm.type_path(ty), "/list" | "/alist")
}

/// Resolve `Vm::expr_decl_type(f, expr)` purely statically at JIT compile time.
/// Returns `None` if the result depends on runtime `src` or an unsupported expression.
fn resolve_static_decl_type(
    vm: &Vm,
    cp: &CProc,
    expr: &Expression,
    prev_load_slot: Option<usize>,
) -> Option<Option<NodeIndex>> {
    let Expression::Base { term, follow } = expr else {
        return Some(None);
    };
    let mut ty: NodeIndex = match &term.elem {
        Term::Expr(inner) if follow.is_empty() => {
            return resolve_static_decl_type(vm, cp, inner, prev_load_slot);
        }
        Term::Expr(inner) => match resolve_static_decl_type(vm, cp, inner, None)? {
            Some(t) => t,
            None => return Some(None),
        },
        Term::Ident(name) if name == "src" => return None,
        Term::Ident(name) if name == "global" => vm.tree.root().index(),
        Term::Ident(name) => {
            let sym = vm.sym_opt(name.as_str())?;
            let mut found_slot: Option<usize> = None;
            for (i, &s) in cp.slot_syms.iter().enumerate() {
                if s == sym {
                    if found_slot.is_some() {
                        return None;
                    }
                    found_slot = Some(i);
                }
            }
            if let Some(slot) = found_slot {
                // Only trust a non-parameter local slot if it was definitely loaded directly
                // by this expression (proving it is already in scope & declared).
                if slot >= cp.fixed_params && !(follow.is_empty() && prev_load_slot == Some(slot)) {
                    return None;
                }
                match cp.slot_types.get(slot).copied().flatten() {
                    Some(t) => t,
                    None => return Some(None),
                }
            } else if cp.ty == vm.tree.root().index() {
                match vm.declared_type(vm.tree.root().index(), name.as_str()) {
                    Some(t) => t,
                    None => return Some(None),
                }
            } else {
                return None;
            }
        }
        Term::GlobalIdent(name) => match vm.declared_type(vm.tree.root().index(), name.as_str()) {
            Some(t) => t,
            None => return Some(None),
        },
        _ => return Some(None),
    };
    for part in follow {
        match &part.elem {
            Follow::Field(_, name) | Follow::StaticField(name) => {
                match vm.declared_type(ty, name.as_str()) {
                    Some(next) => ty = next,
                    None => return Some(None),
                }
            }
            _ => return Some(None),
        }
    }
    Some(Some(ty))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InferSrc {
    Unknown,
    Null,
    Num,
    Obj,
    Path(u32),
    Slot(u16),
    Field(u16),
}

fn analyze_proc(vm: &Vm, cp: &CProc, ops: &[Op]) -> Option<AnalyzedProc> {
    let n = ops.len();
    if n == 0
        || n > MAX_JIT_OPS
        || cp.num_slots as usize > MAX_JIT_SLOTS
        || cp.fixed_params > MAX_JIT_PARAMS
        || !cp.spawns.is_empty()
        || !cp.try_handlers.is_empty()
        || !cp.static_vars.is_empty()
        || is_operator_dot_src(cp.pname)
    {
        return None;
    }

    let num_slots = cp.num_slots as usize;
    let mut slot_kinds = vec![SLOT_KIND_UNUSED; num_slots];
    let mut field_kinds = vec![FIELD_KIND_NONE; n];
    let mut declared_types: Vec<Option<Option<NodeIndex>>> = vec![None; n];
    let mut needs_src_obj = false;
    let mut has_interesting_work = false;
    let mut dead_mask = vec![false; n];

    let set_slot_kind = |kinds: &mut [u8], slot: usize, want: u8| -> Option<()> {
        if slot >= kinds.len() {
            return None;
        }
        if kinds[slot] == SLOT_KIND_UNUSED {
            kinds[slot] = want;
            Some(())
        } else if kinds[slot] == want {
            Some(())
        } else {
            None
        }
    };

    let set_field_kind = |kinds: &mut [u8], pc: usize, want: u8| -> Option<()> {
        if kinds[pc] == FIELD_KIND_NONE {
            kinds[pc] = want;
            Some(())
        } else if kinds[pc] == want {
            Some(())
        } else {
            None
        }
    };

    let allowed_field_ic = |ic: u32| -> Option<(crate::sym::Sym, u8)> {
        let (s, flags) = cp.field_ics.read(ic as usize, |x| (x.sym, x.flags));
        if (flags & FIELD_IC_PLAIN_READ) != 0 {
            return Some((s, flags));
        }
        if s == sym::LEN {
            return Some((s, flags));
        }
        if !vm.static_member_names.contains(&s) && (s == sym::LOC || coord_index_for_sym(s).is_some())
        {
            return Some((s, flags));
        }
        None
    };

    // Pass 1: quick opcode eligibility + direct slot/field constraints.
    let mut pc = 0usize;
    while pc < n {
        let op = canonical_op(ops[pc]);
        match op {
            Op::SavefileCheck(not_sf_pc) => {
                let target = not_sf_pc as usize;
                if target <= pc || target >= n {
                    return None;
                }
                for dead_pc in (pc + 1)..target {
                    dead_mask[dead_pc] = true;
                }
                has_interesting_work = true;
                pc = target;
                continue;
            }
            Op::LoadNull | Op::LoadNum(_) | Op::Pop | Op::KeepExprRoot | Op::Stmt(_)
            | Op::StmtEnd | Op::NextStmt(_) | Op::PopStmtEnd | Op::PopNextStmt(_)
            | Op::LoadDot | Op::StoreDot | Op::StoreDotPop | Op::Ret | Op::RetVoid
            | Op::RangeInit | Op::RangePop(_) | Op::IterPop(_) | Op::SwitchPush
            | Op::SwitchPop => {}

            Op::LoadConst(ci) => match cp.consts.get(ci as usize)? {
                ConstVal::Path(_) | ConstVal::As(_) => {}
                _ => return None,
            },

            Op::LoadSrc => {
                needs_src_obj = true;
                has_interesting_work = true;
            }

            Op::LoadGlobal(_) => {
                has_interesting_work = true;
            }

            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Pow | Op::Mod | Op::FloatMod
            | Op::BitAnd | Op::BitOr | Op::BitXor | Op::LShift | Op::RShift | Op::BitNot
            | Op::Eq | Op::NotEq | Op::Equiv | Op::NotEquiv | Op::Less | Op::Greater
            | Op::LessEq | Op::GreaterEq | Op::LessOrGreater | Op::InRange | Op::Neg
            | Op::Not => {
                has_interesting_work = true;
            }

            Op::Jump(t) => {
                if (t as usize) >= n {
                    return None;
                }
                if (t as usize) <= pc {
                    has_interesting_work = true;
                }
            }
            Op::JumpIfFalse(t)
            | Op::JumpIfFalseKeep(t)
            | Op::JumpIfTrueKeep(t)
            | Op::JumpIfNullKeep(t)
            | Op::NotJumpIfFalse(t)
            | Op::JumpIfEq(t)
            | Op::JumpIfNotEq(t)
            | Op::JumpIfNotLess(t)
            | Op::JumpIfNotLessEq(t)
            | Op::JumpIfNotGreater(t)
            | Op::JumpIfNotGreaterEq(t)
            | Op::RangeNext(t)
            | Op::SwitchMatchExact(t)
            | Op::SwitchMatchRange(t) => {
                if (t as usize) >= n {
                    return None;
                }
                has_interesting_work = true;
            }

            Op::SwitchTable(idx) => {
                let tab = cp.switch_tables.get(idx as usize)?;
                if tab.nums.len() > MAX_JIT_SWITCH_TABLE_ARMS
                    || (tab.default_target as usize) >= n
                    || tab.null_target.is_some_and(|t| (t as usize) >= n)
                    || tab.nums.values().any(|&t| (t as usize) >= n)
                {
                    return None;
                }
                has_interesting_work = true;
            }

            Op::SlotJumpIfFalse(s, t) => {
                if (t as usize) >= n || (s as usize) >= num_slots {
                    return None;
                }
                has_interesting_work = true;
            }
            Op::RangeNextSlot(s, t) => {
                if (t as usize) >= n {
                    return None;
                }
                set_slot_kind(&mut slot_kinds, s as usize, SLOT_KIND_NUM)?;
                has_interesting_work = true;
            }
            Op::IncrSlot(s, _)
            | Op::IncrSlotPop(s, _)
            | Op::SlotAddConst(s, _)
            | Op::SlotAddNum(s)
            | Op::SlotSubNum(s) => {
                set_slot_kind(&mut slot_kinds, s as usize, SLOT_KIND_NUM)?;
                has_interesting_work = true;
            }
            Op::SlotCompound(packed) => {
                let (slot, aop) = unpack_slot_op(packed);
                if matches!(aop, AssignOp::AndAssign | AssignOp::OrAssign) {
                    return None;
                }
                set_slot_kind(&mut slot_kinds, slot, SLOT_KIND_NUM)?;
                has_interesting_work = true;
            }

            Op::LoadSlot(s)
            | Op::LoadSlotRoot(s)
            | Op::StoreSlot(s)
            | Op::InitSlot(s)
            | Op::StoreSlotKeep(s) => {
                if (s as usize) >= num_slots {
                    return None;
                }
            }

            Op::IterStart(spec_idx) => {
                let spec = cp.iter_lists.get(spec_idx as usize)?;
                if !spec.has_in_list {
                    return None;
                }
                has_interesting_work = true;
            }
            Op::IterNextSlot(s, t) => {
                if (t as usize) >= n {
                    return None;
                }
                set_slot_kind(&mut slot_kinds, s as usize, SLOT_KIND_OBJ)?;
                has_interesting_work = true;
            }

            Op::LoadSlotField(s, ic) => {
                if (s as usize) >= num_slots {
                    return None;
                }
                let (sym, flags) = allowed_field_ic(ic)?;
                if sym == sym::LEN {
                    set_slot_kind(&mut slot_kinds, s as usize, SLOT_KIND_LIST)?;
                    set_field_kind(&mut field_kinds, pc, FIELD_KIND_NUM)?;
                } else {
                    set_slot_kind(&mut slot_kinds, s as usize, SLOT_KIND_OBJ)?;
                    if sym == sym::LOC {
                        set_field_kind(&mut field_kinds, pc, FIELD_KIND_OBJ)?;
                    } else if coord_index_for_sym(sym).is_some() && (flags & FIELD_IC_PLAIN_READ) == 0
                    {
                        set_field_kind(&mut field_kinds, pc, FIELD_KIND_NUM)?;
                    }
                }
                has_interesting_work = true;
            }
            Op::AddSlotField(s, ic) => {
                let (sym, flags) = allowed_field_ic(ic)?;
                if sym == sym::LEN || sym == sym::LOC {
                    return None;
                }
                if (flags & FIELD_IC_PLAIN_READ) == 0 && coord_index_for_sym(sym).is_none() {
                    return None;
                }
                set_slot_kind(&mut slot_kinds, s as usize, SLOT_KIND_OBJ)?;
                set_field_kind(&mut field_kinds, pc, FIELD_KIND_NUM)?;
                has_interesting_work = true;
            }
            Op::LoadSelfField(ic) => {
                let (sym, flags) = allowed_field_ic(ic)?;
                if sym == sym::LEN {
                    return None;
                }
                if sym == sym::LOC {
                    set_field_kind(&mut field_kinds, pc, FIELD_KIND_OBJ)?;
                } else if coord_index_for_sym(sym).is_some() && (flags & FIELD_IC_PLAIN_READ) == 0 {
                    set_field_kind(&mut field_kinds, pc, FIELD_KIND_NUM)?;
                }
                needs_src_obj = true;
                has_interesting_work = true;
            }
            Op::LoadInstanceVar(si) => {
                let sym = cp.syms.get(si as usize)?.0;
                if crate::vm_exec::is_special_field_sym(sym)
                    || vm.static_member_names.contains(&sym)
                {
                    return None;
                }
                needs_src_obj = true;
                has_interesting_work = true;
            }
            Op::GetField(ic) => {
                let (sym, flags) = allowed_field_ic(ic)?;
                if sym == sym::LOC {
                    set_field_kind(&mut field_kinds, pc, FIELD_KIND_OBJ)?;
                } else if sym == sym::LEN
                    || (coord_index_for_sym(sym).is_some() && (flags & FIELD_IC_PLAIN_READ) == 0)
                {
                    set_field_kind(&mut field_kinds, pc, FIELD_KIND_NUM)?;
                }
                has_interesting_work = true;
            }
            Op::GetIndex => {
                has_interesting_work = true;
            }

            Op::IsTypeDeclared(idx) => {
                let expr = cp.exprs.get(idx as usize)?;
                let prev_slot = if pc > 0 && !dead_mask[pc - 1] {
                    match canonical_op(ops[pc - 1]) {
                        Op::LoadSlot(s) | Op::LoadSlotRoot(s) => Some(s as usize),
                        _ => None,
                    }
                } else {
                    None
                };
                let resolved = resolve_static_decl_type(vm, cp, expr, prev_slot)?;
                declared_types[pc] = Some(resolved);
                has_interesting_work = true;
            }

            Op::CallNative(nop, argc) => {
                let ok = match (nop, argc) {
                    (
                        NativeOp::Abs
                        | NativeOp::Floor
                        | NativeOp::Ceil
                        | NativeOp::Round
                        | NativeOp::Sqrt
                        | NativeOp::Sin
                        | NativeOp::Cos
                        | NativeOp::Tan
                        | NativeOp::ArcTan
                        | NativeOp::Log
                        | NativeOp::Sign
                        | NativeOp::Trunc
                        | NativeOp::Fract
                        | NativeOp::IsInf
                        | NativeOp::IsNan
                        | NativeOp::IsNull
                        | NativeOp::IsNum
                        | NativeOp::IsList
                        | NativeOp::IsText
                        | NativeOp::IsPath
                        | NativeOp::IsTurf
                        | NativeOp::IsMob
                        | NativeOp::IsObj
                        | NativeOp::IsArea
                        | NativeOp::IsLoc
                        | NativeOp::IsMovable
                        | NativeOp::Length
                        | NativeOp::ValuesSum,
                        1,
                    ) => true,
                    (
                        NativeOp::Round
                        | NativeOp::ArcTan
                        | NativeOp::Log
                        | NativeOp::IsType
                        | NativeOp::IsPath,
                        2,
                    ) => true,
                    (NativeOp::Min | NativeOp::Max, a) if (2..=MAX_JIT_STACK as u8).contains(&a) => {
                        true
                    }
                    (NativeOp::Clamp | NativeOp::Lerp, 3) => true,
                    _ => false,
                };
                if !ok {
                    return None;
                }
                has_interesting_work = true;
            }

            _ => return None,
        }
        pc += 1;
    }

    if !has_interesting_work {
        return None;
    }

    // Pass 1b: lightweight producer-consumer constraint inference for `slot_kinds` and `field_kinds`.
    // Seed with explicit DM slot type declarations for unused slots where unambiguous,
    // after collecting usage constraints first so actual usage wins over untyped/mismatched vars.
    let mut infer_stacks: Vec<Option<Vec<InferSrc>>> = vec![None; n];
    infer_stacks[0] = Some(Vec::new());
    let mut infer_wl = VecDeque::new();
    infer_wl.push_back(0usize);

    let merge_infer = |target: usize,
                       st: &[InferSrc],
                       stacks: &mut [Option<Vec<InferSrc>>],
                       wl: &mut VecDeque<usize>| {
        if target >= n || st.len() > MAX_JIT_STACK {
            return;
        }
        match &mut stacks[target] {
            None => {
                stacks[target] = Some(st.to_vec());
                wl.push_back(target);
            }
            Some(ex) if ex.len() == st.len() => {
                let mut changed = false;
                for (e, &s) in ex.iter_mut().zip(st.iter()) {
                    if *e != s {
                        let next = match (*e, s) {
                            (InferSrc::Null, other) | (other, InferSrc::Null) => other,
                            _ => InferSrc::Unknown,
                        };
                        if *e != next {
                            *e = next;
                            changed = true;
                        }
                    }
                }
                if changed {
                    wl.push_back(target);
                }
            }
            _ => {}
        }
    };

    // Track pairwise equality/copy edges between slots and field-reading PCs.
    let mut eq_pairs: Vec<(InferSrc, InferSrc)> = Vec::new();
    let mut direct_constraints: Vec<(InferSrc, u8)> = Vec::new();
    let mut soft_constraints: Vec<(InferSrc, u8)> = Vec::new();

    while let Some(pc) = infer_wl.pop_front() {
        if dead_mask[pc] {
            continue;
        }
        let Some(mut st) = infer_stacks[pc].clone() else {
            continue;
        };
        let op = canonical_op(ops[pc]);
        let next_pc = pc + 1;

        match op {
            Op::SavefileCheck(t) => {
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::LoadNull => st.push(InferSrc::Null),
            Op::LoadNum(_) | Op::LoadDot | Op::LoadGlobal(_) => st.push(InferSrc::Num),
            Op::LoadConst(ci) => match cp.consts[ci as usize] {
                ConstVal::Path(ty) => st.push(InferSrc::Path(ty.index() as u32)),
                ConstVal::As(_) => st.push(InferSrc::Num),
                _ => return None,
            },
            Op::LoadSrc => st.push(InferSrc::Obj),
            Op::LoadSlot(s) | Op::LoadSlotRoot(s) => st.push(InferSrc::Slot(s)),
            Op::StoreSlot(s) | Op::InitSlot(s) => {
                let v = st.pop()?;
                eq_pairs.push((InferSrc::Slot(s), v));
            }
            Op::StoreSlotKeep(s) => {
                let v = *st.last()?;
                eq_pairs.push((InferSrc::Slot(s), v));
            }
            Op::StoreDot => {
                let v = *st.last()?;
                direct_constraints.push((v, SLOT_KIND_NUM));
            }
            Op::StoreDotPop => {
                let v = st.pop()?;
                direct_constraints.push((v, SLOT_KIND_NUM));
            }
            Op::IncrSlot(_, _) => st.push(InferSrc::Num),
            Op::IncrSlotPop(_, _) | Op::SlotAddConst(_, _) => {}
            Op::SlotAddNum(_) | Op::SlotSubNum(_) => {
                let v = st.pop()?;
                direct_constraints.push((v, SLOT_KIND_NUM));
            }
            Op::SlotCompound(_) => {
                let v = st.pop()?;
                direct_constraints.push((v, SLOT_KIND_NUM));
                st.push(InferSrc::Num);
            }
            Op::Pop | Op::PopStmtEnd | Op::PopNextStmt(_) => {
                st.pop()?;
            }
            Op::KeepExprRoot | Op::Stmt(_) | Op::StmtEnd | Op::NextStmt(_) => {}
            Op::LoadSlotField(_, _) | Op::LoadSelfField(_) | Op::LoadInstanceVar(_) => {
                st.push(InferSrc::Field(pc as u16));
            }
            Op::AddSlotField(_, _) => {
                let v = *st.last()?;
                direct_constraints.push((v, SLOT_KIND_NUM));
                *st.last_mut()? = InferSrc::Num;
            }
            Op::GetField(ic) => {
                let base = st.pop()?;
                let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                if sym == sym::LEN {
                    direct_constraints.push((base, SLOT_KIND_LIST));
                } else {
                    direct_constraints.push((base, SLOT_KIND_OBJ));
                }
                st.push(InferSrc::Field(pc as u16));
            }
            Op::GetIndex => {
                let idx = st.pop()?;
                let base = st.pop()?;
                direct_constraints.push((idx, SLOT_KIND_NUM));
                direct_constraints.push((base, SLOT_KIND_LIST));
                st.push(InferSrc::Field(pc as u16));
            }
            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Pow | Op::Mod | Op::FloatMod
            | Op::BitAnd | Op::BitOr | Op::BitXor | Op::LShift | Op::RShift | Op::Less
            | Op::Greater | Op::LessEq | Op::GreaterEq | Op::LessOrGreater => {
                let r = st.pop()?;
                let l = st.pop()?;
                direct_constraints.push((l, SLOT_KIND_NUM));
                direct_constraints.push((r, SLOT_KIND_NUM));
                st.push(InferSrc::Num);
            }
            Op::Eq | Op::NotEq | Op::Equiv | Op::NotEquiv => {
                let r = st.pop()?;
                let l = st.pop()?;
                eq_pairs.push((l, r));
                st.push(InferSrc::Num);
            }
            Op::InRange => {
                let c = st.pop()?;
                let b = st.pop()?;
                let a = st.pop()?;
                direct_constraints.push((a, SLOT_KIND_NUM));
                direct_constraints.push((b, SLOT_KIND_NUM));
                direct_constraints.push((c, SLOT_KIND_NUM));
                st.push(InferSrc::Num);
            }
            Op::Neg | Op::BitNot => {
                let v = st.pop()?;
                direct_constraints.push((v, SLOT_KIND_NUM));
                st.push(InferSrc::Num);
            }
            Op::Not => {
                st.pop()?;
                st.push(InferSrc::Num);
            }
            Op::IsTypeDeclared(_) => {
                let v = st.pop()?;
                if let Some(Some(ty)) = declared_types[pc] {
                    direct_constraints.push((
                        v,
                        if is_list_type_path(vm, ty) {
                            SLOT_KIND_LIST
                        } else {
                            SLOT_KIND_OBJ
                        },
                    ));
                }
                st.push(InferSrc::Num);
            }
            Op::CallNative(nop, argc) => {
                let mut args = [InferSrc::Unknown; MAX_JIT_STACK];
                for k in (0..argc as usize).rev() {
                    args[k] = st.pop()?;
                }
                match nop {
                    NativeOp::IsMob
                    | NativeOp::IsObj
                    | NativeOp::IsTurf
                    | NativeOp::IsArea
                    | NativeOp::IsLoc
                    | NativeOp::IsMovable => {
                        direct_constraints.push((args[0], SLOT_KIND_OBJ));
                    }
                    NativeOp::IsType => match args[1] {
                        InferSrc::Path(ty_idx) => {
                            let ty = NodeIndex::new(ty_idx as usize);
                            direct_constraints.push((
                                args[0],
                                if is_list_type_path(vm, ty) {
                                    SLOT_KIND_LIST
                                } else {
                                    SLOT_KIND_OBJ
                                },
                            ));
                        }
                        _ => {
                            direct_constraints.push((args[0], SLOT_KIND_OBJ));
                            direct_constraints.push((args[1], SLOT_KIND_OBJ));
                        }
                    },
                    NativeOp::ValuesSum | NativeOp::Length | NativeOp::IsList => {
                        soft_constraints.push((args[0], SLOT_KIND_LIST));
                    }
                    NativeOp::IsNull | NativeOp::IsNum | NativeOp::IsText | NativeOp::IsPath => {}
                    _ => {
                        for &a in &args[..argc as usize] {
                            direct_constraints.push((a, SLOT_KIND_NUM));
                        }
                    }
                }
                st.push(InferSrc::Num);
            }
            Op::RangeInit => {
                let c = st.pop()?;
                let b = st.pop()?;
                let a = st.pop()?;
                direct_constraints.push((a, SLOT_KIND_NUM));
                direct_constraints.push((b, SLOT_KIND_NUM));
                direct_constraints.push((c, SLOT_KIND_NUM));
            }
            Op::RangePop(_) | Op::IterPop(_) | Op::SwitchPop => {}
            Op::RangeNext(exit_pc) => {
                merge_infer(exit_pc as usize, &st, &mut infer_stacks, &mut infer_wl);
                st.push(InferSrc::Num);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::RangeNextSlot(_, exit_pc) | Op::IterNextSlot(_, exit_pc) => {
                merge_infer(exit_pc as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::IterStart(_) => {
                let base = st.pop()?;
                direct_constraints.push((base, SLOT_KIND_LIST));
            }
            Op::SwitchPush => {
                st.pop()?;
            }
            Op::SwitchMatchExact(t) => {
                st.pop()?;
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::SwitchMatchRange(t) => {
                let hi = st.pop()?;
                let lo = st.pop()?;
                direct_constraints.push((lo, SLOT_KIND_NUM));
                direct_constraints.push((hi, SLOT_KIND_NUM));
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::SwitchTable(idx) => {
                let tab = &cp.switch_tables[idx as usize];
                for &t in tab.nums.values() {
                    merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                }
                if let Some(t) = tab.null_target {
                    merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                }
                merge_infer(
                    tab.default_target as usize,
                    &st,
                    &mut infer_stacks,
                    &mut infer_wl,
                );
                continue;
            }
            Op::Jump(t) => {
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::JumpIfFalse(t) | Op::NotJumpIfFalse(t) => {
                st.pop()?;
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::SlotJumpIfFalse(_, t) => {
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::JumpIfFalseKeep(t) => {
                let mut taken = st.clone();
                // On Obj falsy branch, value becomes Null; keep generic src for Num.
                if let Some(top) = taken.last_mut() {
                    if matches!(*top, InferSrc::Obj) {
                        *top = InferSrc::Null;
                    }
                }
                merge_infer(t as usize, &taken, &mut infer_stacks, &mut infer_wl);
                st.pop()?;
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::JumpIfTrueKeep(t) => {
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                st.pop()?;
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::JumpIfNullKeep(t) => {
                let mut taken = st.clone();
                if let Some(top) = taken.last_mut() {
                    *top = InferSrc::Null;
                }
                merge_infer(t as usize, &taken, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::JumpIfEq(t) | Op::JumpIfNotEq(t) => {
                let r = st.pop()?;
                let l = st.pop()?;
                eq_pairs.push((l, r));
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::JumpIfNotLess(t)
            | Op::JumpIfNotLessEq(t)
            | Op::JumpIfNotGreater(t)
            | Op::JumpIfNotGreaterEq(t) => {
                let r = st.pop()?;
                let l = st.pop()?;
                direct_constraints.push((l, SLOT_KIND_NUM));
                direct_constraints.push((r, SLOT_KIND_NUM));
                merge_infer(t as usize, &st, &mut infer_stacks, &mut infer_wl);
                merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
                continue;
            }
            Op::Ret => {
                st.pop()?;
                continue;
            }
            Op::RetVoid => continue,
            _ => return None,
        }

        if next_pc < n {
            merge_infer(next_pc, &st, &mut infer_stacks, &mut infer_wl);
        }
    }

    // Apply hard direct constraints first, then soft hints (e.g., `length`/`values_sum`/`islist`),
    // then declared DM slot types (`cp.slot_types`). Any actual conflicts are rejected in Pass 2.
    for (src, kind) in direct_constraints
        .into_iter()
        .chain(soft_constraints.into_iter())
    {
        match src {
            InferSrc::Slot(s) => {
                if slot_kinds[s as usize] == SLOT_KIND_UNUSED {
                    slot_kinds[s as usize] = kind;
                }
            }
            InferSrc::Field(fpc) => {
                if field_kinds[fpc as usize] == FIELD_KIND_NONE {
                    field_kinds[fpc as usize] = kind;
                }
            }
            _ => {}
        }
    }

    // Seed remaining unclassified slots using declared DM slot types (`cp.slot_types`).
    for (s, &decl_ty) in cp.slot_types.iter().enumerate().take(num_slots) {
        if slot_kinds[s] == SLOT_KIND_UNUSED {
            if let Some(ty) = decl_ty {
                slot_kinds[s] = if is_list_type_path(vm, ty) {
                    SLOT_KIND_LIST
                } else {
                    SLOT_KIND_OBJ
                };
            }
        }
    }

    // Propagate equality/assignment constraints to fixpoint (bounded by 8 iterations).
    let src_kind = |src: InferSrc, sk: &[u8], fk: &[u8]| -> u8 {
        match src {
            InferSrc::Num => SLOT_KIND_NUM,
            InferSrc::Obj => SLOT_KIND_OBJ,
            InferSrc::Slot(s) => sk[s as usize],
            InferSrc::Field(fpc) => fk[fpc as usize],
            InferSrc::Unknown | InferSrc::Null | InferSrc::Path(_) => SLOT_KIND_UNUSED,
        }
    };
    for _ in 0..8 {
        let mut changed = false;
        for &(a, b) in &eq_pairs {
            let ka = src_kind(a, &slot_kinds, &field_kinds);
            let kb = src_kind(b, &slot_kinds, &field_kinds);
            if ka != SLOT_KIND_UNUSED && kb == SLOT_KIND_UNUSED {
                match b {
                    InferSrc::Slot(s) => {
                        slot_kinds[s as usize] = ka;
                        changed = true;
                    }
                    InferSrc::Field(fpc) => {
                        field_kinds[fpc as usize] = ka;
                        changed = true;
                    }
                    _ => {}
                }
            } else if kb != SLOT_KIND_UNUSED && ka == SLOT_KIND_UNUSED {
                match a {
                    InferSrc::Slot(s) => {
                        slot_kinds[s as usize] = kb;
                        changed = true;
                    }
                    InferSrc::Field(fpc) => {
                        field_kinds[fpc as usize] = kb;
                        changed = true;
                    }
                    _ => {}
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Default any remaining touched unclassified slots/fields to Num.
    for (pc, &raw_op) in ops.iter().enumerate() {
        if dead_mask[pc] {
            continue;
        }
        match canonical_op(raw_op) {
            Op::LoadSlot(s)
            | Op::LoadSlotRoot(s)
            | Op::StoreSlot(s)
            | Op::InitSlot(s)
            | Op::StoreSlotKeep(s)
            | Op::SlotJumpIfFalse(s, _) => {
                if slot_kinds[s as usize] == SLOT_KIND_UNUSED {
                    slot_kinds[s as usize] = SLOT_KIND_NUM;
                }
            }
            Op::LoadSlotField(_, _)
            | Op::LoadSelfField(_)
            | Op::LoadInstanceVar(_)
            | Op::GetField(_)
            | Op::GetIndex => {
                if field_kinds[pc] == FIELD_KIND_NONE {
                    field_kinds[pc] = FIELD_KIND_NUM;
                }
            }
            _ => {}
        }
    }

    // Validate `GetIndex` output kind (only Num or Obj supported; List-in-List bails cleanly).
    for (pc, &raw_op) in ops.iter().enumerate() {
        if dead_mask[pc] {
            continue;
        }
        if matches!(canonical_op(raw_op), Op::GetIndex)
            && !matches!(field_kinds[pc], FIELD_KIND_NUM | FIELD_KIND_OBJ)
        {
            return None;
        }
    }

    // Assign `JitFieldICCache` slots for numeric `LoadInstanceVar` ops (packed after `cp.field_ics`).
    let mut inst_cache_slots = vec![u32::MAX; n];
    let mut sym_to_cache: Vec<(u32, u32)> = Vec::new();
    let mut total_mono_caches = cp.field_ics.len();
    for (pc, &raw_op) in ops.iter().enumerate() {
        if dead_mask[pc] {
            continue;
        }
        if let Op::LoadInstanceVar(si) = canonical_op(raw_op) {
            if field_kinds[pc] == FIELD_KIND_NUM {
                let slot = if let Some(&(_, existing)) =
                    sym_to_cache.iter().find(|&&(s, _)| s == si)
                {
                    existing
                } else {
                    let next = total_mono_caches as u32;
                    total_mono_caches += 1;
                    sym_to_cache.push((si, next));
                    next
                };
                inst_cache_slots[pc] = slot;
            }
        }
    }

    // Pass 2: strict worklist abstract interpretation to verify exact stack depths,
    // value kinds (with `Null` widening lattice), range/iter/switch depths, and block leaders.
    let mut leaders = vec![false; n];
    leaders[0] = true;
    let mut entry_states: Vec<Option<PcState>> = vec![None; n];
    let init_state = PcState {
        stack: Vec::new(),
        switch_stack: Vec::new(),
        range_depth: 0,
        iter_depth: 0,
    };
    entry_states[0] = Some(init_state);
    let mut worklist = VecDeque::new();
    worklist.push_back(0usize);

    let mut max_stack = 0usize;
    let mut max_ranges = 0usize;
    let mut max_iters = 0usize;
    let mut max_switches = 0usize;

    let merge_edge = |target: usize,
                      st: &PcState,
                      entry_states: &mut [Option<PcState>],
                      worklist: &mut VecDeque<usize>|
     -> Option<()> {
        if target >= n
            || st.stack.len() > MAX_JIT_STACK
            || st.range_depth > MAX_JIT_RANGES
            || st.iter_depth > MAX_JIT_ITERS
            || st.switch_stack.len() > MAX_JIT_SWITCHES
        {
            return None;
        }
        match &mut entry_states[target] {
            None => {
                entry_states[target] = Some(st.clone());
                worklist.push_back(target);
                Some(())
            }
            Some(existing) => {
                if existing.stack.len() != st.stack.len()
                    || existing.switch_stack.len() != st.switch_stack.len()
                    || existing.range_depth != st.range_depth
                    || existing.iter_depth != st.iter_depth
                {
                    return None;
                }
                let mut changed = false;
                for (ex, &inc) in existing.stack.iter_mut().zip(st.stack.iter()) {
                    let joined = join_val_kind(*ex, inc)?;
                    if *ex != joined {
                        *ex = joined;
                        changed = true;
                    }
                }
                for (ex, &inc) in existing.switch_stack.iter_mut().zip(st.switch_stack.iter()) {
                    let joined = join_val_kind(*ex, inc)?;
                    if *ex != joined {
                        *ex = joined;
                        changed = true;
                    }
                }
                if changed {
                    worklist.push_back(target);
                }
                Some(())
            }
        }
    };

    let field_val_kind = |fk: u8| -> Option<ValKind> {
        match fk {
            FIELD_KIND_NUM => Some(ValKind::NumOrNull),
            FIELD_KIND_OBJ => Some(ValKind::Obj),
            FIELD_KIND_LIST => Some(ValKind::List),
            _ => None,
        }
    };

    while let Some(pc) = worklist.pop_front() {
        if dead_mask[pc] {
            return None;
        }
        let mut st = entry_states[pc].clone().unwrap();
        let op = canonical_op(ops[pc]);
        let next_pc = pc + 1;

        let pop_num = |st: &mut PcState| -> Option<()> {
            match st.stack.pop()? {
                ValKind::NumOrNull | ValKind::Null => Some(()),
                _ => None,
            }
        };

        match op {
            Op::SavefileCheck(not_sf_pc) => match *st.stack.last()? {
                ValKind::Null | ValKind::NumOrNull | ValKind::List => {
                    let t = not_sf_pc as usize;
                    leaders[t] = true;
                    if next_pc < n {
                        leaders[next_pc] = true;
                    }
                    merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                    continue;
                }
                ValKind::Obj | ValKind::Path(_) => return None,
            },
            Op::LoadNull => st.stack.push(ValKind::Null),
            Op::LoadNum(_) | Op::LoadDot | Op::LoadGlobal(_) => {
                st.stack.push(ValKind::NumOrNull);
            }
            Op::LoadConst(ci) => match cp.consts[ci as usize] {
                ConstVal::Path(ty) => st.stack.push(ValKind::Path(ty.index() as u32)),
                ConstVal::As(_) => st.stack.push(ValKind::NumOrNull),
                _ => return None,
            },
            Op::LoadSrc => st.stack.push(ValKind::Obj),
            Op::LoadSlot(s) | Op::LoadSlotRoot(s) => match slot_kinds[s as usize] {
                SLOT_KIND_NUM => st.stack.push(ValKind::NumOrNull),
                SLOT_KIND_OBJ => st.stack.push(ValKind::Obj),
                SLOT_KIND_LIST => st.stack.push(ValKind::List),
                _ => return None,
            },
            Op::StoreSlot(s) | Op::InitSlot(s) => {
                let v = st.stack.pop()?;
                match (slot_kinds[s as usize], v) {
                    (SLOT_KIND_NUM, ValKind::NumOrNull | ValKind::Null)
                    | (SLOT_KIND_OBJ, ValKind::Obj | ValKind::Null)
                    | (SLOT_KIND_LIST, ValKind::List | ValKind::Null) => {}
                    _ => return None,
                }
            }
            Op::StoreSlotKeep(s) => {
                let v = *st.stack.last()?;
                match (slot_kinds[s as usize], v) {
                    (SLOT_KIND_NUM, ValKind::NumOrNull | ValKind::Null)
                    | (SLOT_KIND_OBJ, ValKind::Obj | ValKind::Null)
                    | (SLOT_KIND_LIST, ValKind::List | ValKind::Null) => {}
                    _ => return None,
                }
            }
            Op::StoreDot => {
                if !matches!(st.stack.last()?, ValKind::NumOrNull | ValKind::Null) {
                    return None;
                }
            }
            Op::StoreDotPop => {
                pop_num(&mut st)?;
            }
            Op::IncrSlot(_, _) => {
                st.stack.push(ValKind::NumOrNull);
            }
            Op::IncrSlotPop(_, _) | Op::SlotAddConst(_, _) => {}
            Op::SlotAddNum(_) | Op::SlotSubNum(_) => {
                pop_num(&mut st)?;
            }
            Op::SlotCompound(_) => {
                pop_num(&mut st)?;
                st.stack.push(ValKind::NumOrNull);
            }
            Op::Pop | Op::PopStmtEnd | Op::PopNextStmt(_) => {
                st.stack.pop()?;
            }
            Op::KeepExprRoot | Op::Stmt(_) | Op::StmtEnd | Op::NextStmt(_) => {}

            Op::LoadSlotField(s, ic) => {
                let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                match slot_kinds[s as usize] {
                    SLOT_KIND_LIST if sym == sym::LEN => st.stack.push(ValKind::NumOrNull),
                    SLOT_KIND_OBJ if sym != sym::LEN => {
                        st.stack.push(field_val_kind(field_kinds[pc])?);
                    }
                    _ => return None,
                }
            }
            Op::AddSlotField(s, _) => {
                if slot_kinds[s as usize] != SLOT_KIND_OBJ {
                    return None;
                }
                if !matches!(st.stack.last()?, ValKind::NumOrNull | ValKind::Null) {
                    return None;
                }
                *st.stack.last_mut()? = ValKind::NumOrNull;
            }
            Op::LoadSelfField(_) | Op::LoadInstanceVar(_) => {
                st.stack.push(field_val_kind(field_kinds[pc])?);
            }
            Op::GetField(ic) => {
                let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                match st.stack.pop()? {
                    ValKind::List if sym == sym::LEN => st.stack.push(ValKind::NumOrNull),
                    ValKind::Obj if sym != sym::LEN => {
                        st.stack.push(field_val_kind(field_kinds[pc])?);
                    }
                    ValKind::Null => {
                        // `null.field` always bails at runtime -> keep type valid.
                        st.stack.push(field_val_kind(field_kinds[pc])?);
                    }
                    _ => return None,
                }
            }
            Op::GetIndex => {
                pop_num(&mut st)?;
                match st.stack.pop()? {
                    ValKind::List | ValKind::Null => {
                        st.stack.push(field_val_kind(field_kinds[pc])?);
                    }
                    _ => return None,
                }
            }

            Op::Add | Op::Sub | Op::Mul | Op::Div | Op::Pow | Op::Mod | Op::FloatMod
            | Op::BitAnd | Op::BitOr | Op::BitXor | Op::LShift | Op::RShift | Op::Less
            | Op::Greater | Op::LessEq | Op::GreaterEq | Op::LessOrGreater => {
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                st.stack.push(ValKind::NumOrNull);
            }
            Op::Eq | Op::NotEq => {
                let r = st.stack.pop()?;
                let l = st.stack.pop()?;
                let ok = !matches!(l, ValKind::Path(_)) && !matches!(r, ValKind::Path(_))
                    || matches!((l, r), (ValKind::Path(_), ValKind::Path(_)));
                if !ok {
                    return None;
                }
                st.stack.push(ValKind::NumOrNull);
            }
            Op::Equiv | Op::NotEquiv => {
                let r = st.stack.pop()?;
                let l = st.stack.pop()?;
                match (l, r) {
                    (ValKind::NumOrNull | ValKind::Null, ValKind::NumOrNull | ValKind::Null)
                    | (ValKind::Obj | ValKind::Null, ValKind::Obj | ValKind::Null) => {}
                    _ => return None,
                }
                st.stack.push(ValKind::NumOrNull);
            }
            Op::InRange => {
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                st.stack.push(ValKind::NumOrNull);
            }
            Op::Neg | Op::BitNot => {
                pop_num(&mut st)?;
                st.stack.push(ValKind::NumOrNull);
            }
            Op::Not => {
                st.stack.pop()?;
                st.stack.push(ValKind::NumOrNull);
            }
            Op::IsTypeDeclared(_) => {
                let v = st.stack.pop()?;
                if matches!(v, ValKind::Path(_)) {
                    return None;
                }
                st.stack.push(ValKind::NumOrNull);
            }

            Op::CallNative(nop, argc) => {
                let mut args = [ValKind::Null; MAX_JIT_STACK];
                for k in (0..argc as usize).rev() {
                    args[k] = st.stack.pop()?;
                }
                match nop {
                    NativeOp::IsNull
                    | NativeOp::IsNum
                    | NativeOp::IsList
                    | NativeOp::IsText
                    | NativeOp::IsTurf
                    | NativeOp::IsMob
                    | NativeOp::IsObj
                    | NativeOp::IsArea
                    | NativeOp::IsLoc
                    | NativeOp::IsMovable
                    | NativeOp::ValuesSum
                    | NativeOp::Length => {}
                    NativeOp::IsPath => {
                        if argc == 2
                            && !matches!(
                                (args[0], args[1]),
                                (ValKind::Path(_), ValKind::Path(_))
                                    | (ValKind::Null | ValKind::NumOrNull | ValKind::Obj | ValKind::List, _)
                            )
                        {
                            return None;
                        }
                    }
                    NativeOp::IsType => match (args[0], args[1]) {
                        (
                            ValKind::Obj | ValKind::List | ValKind::NumOrNull | ValKind::Null,
                            ValKind::Path(_) | ValKind::Obj | ValKind::Null,
                        ) => {}
                        _ => return None,
                    },
                    _ => {
                        for &a in &args[..argc as usize] {
                            if !matches!(a, ValKind::NumOrNull | ValKind::Null) {
                                return None;
                            }
                        }
                    }
                }
                st.stack.push(ValKind::NumOrNull);
            }

            Op::RangeInit => {
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                st.range_depth += 1;
                max_ranges = max_ranges.max(st.range_depth);
            }
            Op::RangePop(cnt) => {
                st.range_depth = st.range_depth.checked_sub(cnt as usize)?;
            }
            Op::RangeNext(exit_pc) => {
                if st.range_depth == 0 {
                    return None;
                }
                let exit = exit_pc as usize;
                leaders[exit] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(exit, &st, &mut entry_states, &mut worklist)?;
                st.stack.push(ValKind::NumOrNull);
                max_stack = max_stack.max(st.stack.len());
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::RangeNextSlot(_, exit_pc) => {
                if st.range_depth == 0 {
                    return None;
                }
                let exit = exit_pc as usize;
                leaders[exit] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(exit, &st, &mut entry_states, &mut worklist)?;
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }

            Op::IterStart(_) => {
                match st.stack.pop()? {
                    ValKind::List | ValKind::Null => {}
                    _ => return None,
                }
                st.iter_depth += 1;
                max_iters = max_iters.max(st.iter_depth);
            }
            Op::IterPop(cnt) => {
                st.iter_depth = st.iter_depth.checked_sub(cnt as usize)?;
            }
            Op::IterNextSlot(_, exit_pc) => {
                if st.iter_depth == 0 {
                    return None;
                }
                let exit = exit_pc as usize;
                leaders[exit] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(exit, &st, &mut entry_states, &mut worklist)?;
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }

            Op::SwitchPush => {
                let v = st.stack.pop()?;
                let sk = match v {
                    ValKind::NumOrNull | ValKind::Null => ValKind::NumOrNull,
                    ValKind::Obj => ValKind::Obj,
                    _ => return None,
                };
                st.switch_stack.push(sk);
                max_switches = max_switches.max(st.switch_stack.len());
            }
            Op::SwitchPop => {
                st.switch_stack.pop()?;
            }
            Op::SwitchMatchExact(target) => {
                let sw_kind = *st.switch_stack.last()?;
                let case_kind = st.stack.pop()?;
                match (sw_kind, case_kind) {
                    (ValKind::NumOrNull, ValKind::NumOrNull | ValKind::Null)
                    | (ValKind::Obj, ValKind::Obj | ValKind::Null) => {}
                    _ => return None,
                }
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                // Fallthrough keeps switch value; taken pops it!
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                st.switch_stack.pop()?;
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::SwitchMatchRange(target) => {
                let sw_kind = *st.switch_stack.last()?;
                if sw_kind != ValKind::NumOrNull {
                    return None;
                }
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                st.switch_stack.pop()?;
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::SwitchTable(idx) => {
                let sw_kind = st.switch_stack.pop()?;
                if sw_kind != ValKind::NumOrNull {
                    return None;
                }
                let tab = &cp.switch_tables[idx as usize];
                for &t in tab.nums.values() {
                    leaders[t as usize] = true;
                    merge_edge(t as usize, &st, &mut entry_states, &mut worklist)?;
                }
                if let Some(t) = tab.null_target {
                    leaders[t as usize] = true;
                    merge_edge(t as usize, &st, &mut entry_states, &mut worklist)?;
                }
                let def = tab.default_target as usize;
                leaders[def] = true;
                merge_edge(def, &st, &mut entry_states, &mut worklist)?;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                continue;
            }

            Op::Jump(target) => {
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::JumpIfFalse(target) | Op::NotJumpIfFalse(target) => {
                st.stack.pop()?;
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::SlotJumpIfFalse(_, target) => {
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::JumpIfFalseKeep(target) => {
                let top = *st.stack.last()?;
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                match top {
                    ValKind::NumOrNull => {
                        merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                        st.stack.pop()?;
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::Null => {
                        // Always falsy -> only taken edge reachable.
                        merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::Obj | ValKind::List => {
                        // On falsy taken edge, live Obj/List MUST be Value::Null!
                        let mut taken = st.clone();
                        *taken.stack.last_mut().unwrap() = ValKind::Null;
                        merge_edge(t, &taken, &mut entry_states, &mut worklist)?;
                        st.stack.pop()?;
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::Path(_) => {
                        // Path is always truthy -> pops and falls through.
                        st.stack.pop()?;
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                }
                continue;
            }
            Op::JumpIfTrueKeep(target) => {
                let top = *st.stack.last()?;
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                match top {
                    ValKind::Null => {
                        // Always falsy -> pops and falls through.
                        st.stack.pop()?;
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::Path(_) => {
                        // Always truthy -> taken keeps Path.
                        merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::NumOrNull | ValKind::Obj | ValKind::List => {
                        merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                        st.stack.pop()?;
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                }
                continue;
            }
            Op::JumpIfNullKeep(target) => {
                let top = *st.stack.last()?;
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                match top {
                    ValKind::Null => {
                        merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::Path(_) => {
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                    ValKind::NumOrNull | ValKind::Obj | ValKind::List => {
                        let mut taken = st.clone();
                        *taken.stack.last_mut().unwrap() = ValKind::Null;
                        merge_edge(t, &taken, &mut entry_states, &mut worklist)?;
                        merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                    }
                }
                continue;
            }
            Op::JumpIfEq(target) | Op::JumpIfNotEq(target) => {
                let r = st.stack.pop()?;
                let l = st.stack.pop()?;
                let ok = !matches!(l, ValKind::Path(_)) && !matches!(r, ValKind::Path(_))
                    || matches!((l, r), (ValKind::Path(_), ValKind::Path(_)));
                if !ok {
                    return None;
                }
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }
            Op::JumpIfNotLess(target)
            | Op::JumpIfNotLessEq(target)
            | Op::JumpIfNotGreater(target)
            | Op::JumpIfNotGreaterEq(target) => {
                pop_num(&mut st)?;
                pop_num(&mut st)?;
                let t = target as usize;
                leaders[t] = true;
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                merge_edge(t, &st, &mut entry_states, &mut worklist)?;
                merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
                continue;
            }

            Op::Ret => {
                match st.stack.pop()? {
                    ValKind::NumOrNull | ValKind::Null | ValKind::Obj => {}
                    _ => return None,
                }
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                continue;
            }
            Op::RetVoid => {
                if next_pc < n {
                    leaders[next_pc] = true;
                }
                continue;
            }

            _ => return None,
        }

        max_stack = max_stack.max(st.stack.len());
        if next_pc < n {
            merge_edge(next_pc, &st, &mut entry_states, &mut worklist)?;
        }
    }

    let mut param_kinds = [SLOT_KIND_UNUSED; MAX_JIT_PARAMS];
    for (i, slot_kind) in slot_kinds.iter().take(cp.fixed_params).enumerate() {
        param_kinds[i] = *slot_kind;
    }

    Some(AnalyzedProc {
        slot_kinds,
        param_kinds,
        field_kinds,
        inst_cache_slots,
        total_mono_caches,
        declared_types,
        needs_src_obj,
        max_stack,
        max_ranges,
        max_iters,
        max_switches,
        leaders,
        entry_states,
    })
}

// ---------------------------------------------------------------------------
// Cranelift IR Emitter
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum FieldSlowKind {
    FieldIC(u32),
    InstanceVar(u32, u32), // (sym_idx, cache_idx)
}

fn emit_switch_bsearch(
    b: &mut FunctionBuilder<'_>,
    bits_val: ClifVal,
    entries: &[(u32, u32)],
    pc_blocks: &[Option<Block>],
    default_blk: Block,
) {
    if entries.is_empty() {
        b.ins().jump(default_blk, &[]);
        return;
    }
    if entries.len() == 1 {
        let (key, target_pc) = entries[0];
        let k = b.ins().iconst(types::I32, key as i64);
        let eq = b.ins().icmp(IntCC::Equal, bits_val, k);
        b.ins()
            .brif(eq, pc_blocks[target_pc as usize].unwrap(), &[], default_blk, &[]);
        return;
    }
    let mid = entries.len() / 2;
    let (key, target_pc) = entries[mid];
    let k = b.ins().iconst(types::I32, key as i64);
    let eq = b.ins().icmp(IntCC::Equal, bits_val, k);
    let ne_blk = b.create_block();
    b.ins()
        .brif(eq, pc_blocks[target_pc as usize].unwrap(), &[], ne_blk, &[]);
    b.switch_to_block(ne_blk);
    let lt = b.ins().icmp(IntCC::UnsignedLessThan, bits_val, k);
    let lo_blk = if mid > 0 {
        b.create_block()
    } else {
        default_blk
    };
    let hi_blk = if mid + 1 < entries.len() {
        b.create_block()
    } else {
        default_blk
    };
    b.ins().brif(lt, lo_blk, &[], hi_blk, &[]);
    if mid > 0 {
        b.switch_to_block(lo_blk);
        emit_switch_bsearch(b, bits_val, &entries[..mid], pc_blocks, default_blk);
    }
    if mid + 1 < entries.len() {
        b.switch_to_block(hi_blk);
        emit_switch_bsearch(b, bits_val, &entries[mid + 1..], pc_blocks, default_blk);
    }
}

fn compile_to_native(engine: &mut JitEngine, vm: &Vm, cp: &CProc) -> Option<Box<JitCompiled>> {
    if engine.compiled.len() >= MAX_JIT_PROCS_PER_THREAD {
        return None;
    }
    let ops: Vec<Op> = cp.main.code.read_slice(|s| s.to_vec());
    let analyzed = analyze_proc(vm, cp, &ops)?;

    let ptr_ty = engine.module.target_config().pointer_type();
    let mut sig = engine.module.make_signature();
    sig.params.push(AbiParam::new(ptr_ty));
    sig.returns.push(AbiParam::new(types::I32));

    let fn_id_num = engine.next_id;
    engine.next_id += 1;
    let sym_name = format!("dmrun_jit_p{fn_id_num}");
    let func_id = engine
        .module
        .declare_function(&sym_name, Linkage::Local, &sig)
        .ok()?;

    let mut ctx = engine.module.make_context();
    ctx.func.signature = sig;

    let fn_read_field = engine
        .module
        .declare_func_in_func(engine.helpers.read_num_field, &mut ctx.func);
    let fn_read_inst = engine
        .module
        .declare_func_in_func(engine.helpers.read_instance_num, &mut ctx.func);
    let fn_read_coord = engine
        .module
        .declare_func_in_func(engine.helpers.read_coord_field, &mut ctx.func);
    let fn_read_obj_field = engine
        .module
        .declare_func_in_func(engine.helpers.read_obj_field, &mut ctx.func);
    let fn_read_inst_obj = engine
        .module
        .declare_func_in_func(engine.helpers.read_instance_obj, &mut ctx.func);
    let fn_read_list_field = engine
        .module
        .declare_func_in_func(engine.helpers.read_list_field, &mut ctx.func);
    let fn_read_inst_list = engine
        .module
        .declare_func_in_func(engine.helpers.read_instance_list, &mut ctx.func);
    let fn_read_global = engine
        .module
        .declare_func_in_func(engine.helpers.read_global_num, &mut ctx.func);
    let fn_iter_start = engine
        .module
        .declare_func_in_func(engine.helpers.iter_start, &mut ctx.func);
    let fn_list_get_num = engine
        .module
        .declare_func_in_func(engine.helpers.list_get_num, &mut ctx.func);
    let fn_list_get_obj = engine
        .module
        .declare_func_in_func(engine.helpers.list_get_obj, &mut ctx.func);
    let fn_list_len = engine
        .module
        .declare_func_in_func(engine.helpers.list_len, &mut ctx.func);
    let fn_length_list = engine
        .module
        .declare_func_in_func(engine.helpers.length_list, &mut ctx.func);
    let fn_length_obj_ok = engine
        .module
        .declare_func_in_func(engine.helpers.length_obj_ok, &mut ctx.func);
    let fn_values_sum = engine
        .module
        .declare_func_in_func(engine.helpers.values_sum, &mut ctx.func);
    let fn_obj_kind = engine
        .module
        .declare_func_in_func(engine.helpers.obj_kind, &mut ctx.func);
    let fn_istype_obj = engine
        .module
        .declare_func_in_func(engine.helpers.istype_obj, &mut ctx.func);
    let fn_istype_obj_obj = engine
        .module
        .declare_func_in_func(engine.helpers.istype_obj_obj, &mut ctx.func);
    let fn_istype_list = engine
        .module
        .declare_func_in_func(engine.helpers.istype_list, &mut ctx.func);
    let fn_equiv_obj = engine
        .module
        .declare_func_in_func(engine.helpers.equiv_obj, &mut ctx.func);
    let fn_fmodf = engine
        .module
        .declare_func_in_func(engine.helpers.fmodf, &mut ctx.func);
    let fn_powf = engine
        .module
        .declare_func_in_func(engine.helpers.powf, &mut ctx.func);
    let fn_clamp = engine
        .module
        .declare_func_in_func(engine.helpers.clamp, &mut ctx.func);
    let fn_sin = engine
        .module
        .declare_func_in_func(engine.helpers.sin, &mut ctx.func);
    let fn_cos = engine
        .module
        .declare_func_in_func(engine.helpers.cos, &mut ctx.func);
    let fn_tan = engine
        .module
        .declare_func_in_func(engine.helpers.tan, &mut ctx.func);
    let fn_arctan1 = engine
        .module
        .declare_func_in_func(engine.helpers.arctan1, &mut ctx.func);
    let fn_arctan2 = engine
        .module
        .declare_func_in_func(engine.helpers.arctan2, &mut ctx.func);
    let fn_log1 = engine
        .module
        .declare_func_in_func(engine.helpers.log1, &mut ctx.func);
    let fn_log2 = engine
        .module
        .declare_func_in_func(engine.helpers.log2, &mut ctx.func);
    let fn_assign_shl = engine
        .module
        .declare_func_in_func(engine.helpers.assign_shl, &mut ctx.func);
    let fn_assign_shr = engine
        .module
        .declare_func_in_func(engine.helpers.assign_shr, &mut ctx.func);

    let off_obj_pages_ptr = std::mem::offset_of!(JitCtx, obj_pages_ptr) as i32;
    let off_obj_pages_len = std::mem::offset_of!(JitCtx, obj_pages_len) as i32;
    let off_mono_caches_ptr = std::mem::offset_of!(JitCtx, mono_caches_ptr) as i32;
    let off_num_args = std::mem::offset_of!(JitCtx, num_args) as i32;
    let off_num_arg_tags = std::mem::offset_of!(JitCtx, num_arg_tags) as i32;
    let off_obj_args = std::mem::offset_of!(JitCtx, obj_args) as i32;
    let off_list_args = std::mem::offset_of!(JitCtx, list_args) as i32;
    let off_iter_ptrs = std::mem::offset_of!(JitCtx, iter_ptrs) as i32;
    let off_iter_lens = std::mem::offset_of!(JitCtx, iter_lens) as i32;
    let off_max_budget = std::mem::offset_of!(JitCtx, max_budget) as i32;
    let off_budget_used = std::mem::offset_of!(JitCtx, budget_used) as i32;
    let off_src_obj = std::mem::offset_of!(JitCtx, src_obj) as i32;
    let off_out_num = std::mem::offset_of!(JitCtx, out_num) as i32;
    let off_out_obj = std::mem::offset_of!(JitCtx, out_obj) as i32;
    let ptr_bytes = ptr_ty.bytes() as i32;

    // Struct offsets for inline ObjTable + VarStore reads.
    let off_obj_ty = std::mem::offset_of!(Obj, ty) as i32;
    let off_obj_kind = std::mem::offset_of!(Obj, kind) as i32;
    let off_obj_xyz = std::mem::offset_of!(Obj, xyz) as i32;
    let off_obj_own_layout = (std::mem::offset_of!(Obj, vars)
        + std::mem::offset_of!(VarStore, own)
        + std::mem::offset_of!(OwnVars, layout)) as i32;
    let off_obj_own_vals = (std::mem::offset_of!(Obj, vars)
        + std::mem::offset_of!(VarStore, own)
        + std::mem::offset_of!(OwnVars, vals)) as i32;
    let off_obj_defaults =
        (std::mem::offset_of!(Obj, vars) + std::mem::offset_of!(VarStore, defaults)) as i32;
    let site_stride = std::mem::size_of::<JitFieldICCache>() as i64;
    let entry_stride = std::mem::size_of::<JitMonoFieldCache>() as i64;
    let off_mc_layout = std::mem::offset_of!(JitMonoFieldCache, layout_word) as i32;
    let off_mc_defaults = std::mem::offset_of!(JitMonoFieldCache, defaults_word) as i32;
    let off_mc_val_off = std::mem::offset_of!(JitMonoFieldCache, val_offset_or_bits) as i32;
    let off_mc_ty = std::mem::offset_of!(JitMonoFieldCache, ty_idx) as i32;
    let off_mc_kind = std::mem::offset_of!(JitMonoFieldCache, kind) as i32;
    let off_mc_mode = std::mem::offset_of!(JitMonoFieldCache, mode) as i32;

    let ty_dm_filter_idx = vm.ty_dm_filter.map(|t| t.index() as u32);
    let val_layout = value_num_null_jit_layout();

    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut engine.fbx);

        let entry_block = b.create_block();
        b.append_block_params_for_function_params(entry_block);
        let bailout_block = b.create_block();

        let n = ops.len();
        let mut pc_blocks: Vec<Option<Block>> = vec![None; n];
        for pc in 0..n {
            if analyzed.leaders[pc] && analyzed.entry_states[pc].is_some() {
                pc_blocks[pc] = Some(b.create_block());
            }
        }

        // Declare SSA variables for local slots, operand stack, range loops, list iters, switches.
        let num_slots = analyzed.slot_kinds.len();
        let mut slot_val: Vec<Variable> = Vec::with_capacity(num_slots);
        let mut slot_tag: Vec<Variable> = Vec::with_capacity(num_slots);
        let mut slot_obj: Vec<Variable> = Vec::with_capacity(num_slots);
        let mut slot_list: Vec<Variable> = Vec::with_capacity(num_slots);
        for _ in 0..num_slots {
            slot_val.push(b.declare_var(types::F32));
            slot_tag.push(b.declare_var(types::I8));
            slot_obj.push(b.declare_var(types::I32));
            slot_list.push(b.declare_var(ptr_ty));
        }

        let mut stack_val: Vec<Variable> = Vec::with_capacity(analyzed.max_stack);
        let mut stack_tag: Vec<Variable> = Vec::with_capacity(analyzed.max_stack);
        let mut stack_obj: Vec<Variable> = Vec::with_capacity(analyzed.max_stack);
        let mut stack_list: Vec<Variable> = Vec::with_capacity(analyzed.max_stack);
        for _ in 0..analyzed.max_stack {
            stack_val.push(b.declare_var(types::F32));
            stack_tag.push(b.declare_var(types::I8));
            stack_obj.push(b.declare_var(types::I32));
            stack_list.push(b.declare_var(ptr_ty));
        }

        let mut r_cur: Vec<Variable> = Vec::with_capacity(analyzed.max_ranges);
        let mut r_end: Vec<Variable> = Vec::with_capacity(analyzed.max_ranges);
        let mut r_step: Vec<Variable> = Vec::with_capacity(analyzed.max_ranges);
        for _ in 0..analyzed.max_ranges {
            r_cur.push(b.declare_var(types::F32));
            r_end.push(b.declare_var(types::F32));
            r_step.push(b.declare_var(types::F32));
        }

        let mut it_ptr: Vec<Variable> = Vec::with_capacity(analyzed.max_iters);
        let mut it_len: Vec<Variable> = Vec::with_capacity(analyzed.max_iters);
        let mut it_idx: Vec<Variable> = Vec::with_capacity(analyzed.max_iters);
        for _ in 0..analyzed.max_iters {
            it_ptr.push(b.declare_var(ptr_ty));
            it_len.push(b.declare_var(types::I64));
            it_idx.push(b.declare_var(types::I64));
        }

        let mut sw_val: Vec<Variable> = Vec::with_capacity(analyzed.max_switches);
        let mut sw_tag: Vec<Variable> = Vec::with_capacity(analyzed.max_switches);
        let mut sw_obj: Vec<Variable> = Vec::with_capacity(analyzed.max_switches);
        for _ in 0..analyzed.max_switches {
            sw_val.push(b.declare_var(types::F32));
            sw_tag.push(b.declare_var(types::I8));
            sw_obj.push(b.declare_var(types::I32));
        }

        let dot_val = b.declare_var(types::F32);
        let dot_tag = b.declare_var(types::I8);
        let budget_var = b.declare_var(types::I64);
        let backedge_var = b.declare_var(types::I64);
        let max_budget_var = b.declare_var(types::I64);
        let src_obj_var = b.declare_var(types::I32);
        let obj_pages_ptr_var = b.declare_var(ptr_ty);
        let obj_pages_len_var = b.declare_var(types::I64);
        let mono_caches_ptr_var = b.declare_var(ptr_ty);
        let field_tmp_val = b.declare_var(types::F32);
        let field_tmp_tag = b.declare_var(types::I8);
        let tmp_i32_var = b.declare_var(types::I32);
        let out_slot =
            b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 8, 3));

        // --- Entry block ---
        b.switch_to_block(entry_block);
        let ctx_ptr = b.block_params(entry_block)[0];
        let fzero = b.ins().f32const(0.0);
        let fone = b.ins().f32const(1.0);
        let zero8 = b.ins().iconst(types::I8, 0);
        let null_obj32 = b.ins().iconst(types::I32, NULL_OBJ_ID as i64);
        let zero64 = b.ins().iconst(types::I64, 0);
        let zero_ptr = b.ins().iconst(ptr_ty, 0);

        let max_b = b
            .ins()
            .load(types::I64, MemFlagsData::trusted(), ctx_ptr, off_max_budget);
        b.def_var(max_budget_var, max_b);
        b.def_var(budget_var, zero64);
        b.def_var(backedge_var, zero64);
        b.def_var(dot_val, fzero);
        b.def_var(dot_tag, zero8);
        let src_obj_init = b
            .ins()
            .load(types::I32, MemFlagsData::trusted(), ctx_ptr, off_src_obj);
        b.def_var(src_obj_var, src_obj_init);
        let pages_ptr_init =
            b.ins()
                .load(ptr_ty, MemFlagsData::trusted(), ctx_ptr, off_obj_pages_ptr);
        let pages_len_init =
            b.ins()
                .load(types::I64, MemFlagsData::trusted(), ctx_ptr, off_obj_pages_len);
        let mono_ptr_init =
            b.ins()
                .load(ptr_ty, MemFlagsData::trusted(), ctx_ptr, off_mono_caches_ptr);
        b.def_var(obj_pages_ptr_var, pages_ptr_init);
        b.def_var(obj_pages_len_var, pages_len_init);
        b.def_var(mono_caches_ptr_var, mono_ptr_init);
        b.def_var(field_tmp_val, fzero);
        b.def_var(field_tmp_tag, zero8);
        b.def_var(tmp_i32_var, null_obj32);

        let has_num_params = analyzed.param_kinds[..cp.fixed_params]
            .contains(&SLOT_KIND_NUM);
        let has_obj_params = analyzed.param_kinds[..cp.fixed_params]
            .contains(&SLOT_KIND_OBJ);
        let has_list_params = analyzed.param_kinds[..cp.fixed_params]
            .contains(&SLOT_KIND_LIST);

        let num_args_ptr = has_num_params
            .then(|| b.ins().load(ptr_ty, MemFlagsData::trusted(), ctx_ptr, off_num_args));
        let num_arg_tags_ptr = has_num_params
            .then(|| b.ins().load(ptr_ty, MemFlagsData::trusted(), ctx_ptr, off_num_arg_tags));
        let obj_args_ptr = has_obj_params
            .then(|| b.ins().load(ptr_ty, MemFlagsData::trusted(), ctx_ptr, off_obj_args));
        let list_args_ptr = has_list_params
            .then(|| b.ins().load(ptr_ty, MemFlagsData::trusted(), ctx_ptr, off_list_args));

        for s in 0..num_slots {
            if s < cp.fixed_params {
                match analyzed.slot_kinds[s] {
                    SLOT_KIND_NUM => {
                        let v = b.ins().load(
                            types::F32,
                            MemFlagsData::trusted(),
                            num_args_ptr.unwrap(),
                            (s * 4) as i32,
                        );
                        let t = b.ins().load(
                            types::I8,
                            MemFlagsData::trusted(),
                            num_arg_tags_ptr.unwrap(),
                            s as i32,
                        );
                        b.def_var(slot_val[s], v);
                        b.def_var(slot_tag[s], t);
                        b.def_var(slot_obj[s], null_obj32);
                        b.def_var(slot_list[s], zero_ptr);
                    }
                    SLOT_KIND_OBJ => {
                        let id = b.ins().load(
                            types::I32,
                            MemFlagsData::trusted(),
                            obj_args_ptr.unwrap(),
                            (s * 4) as i32,
                        );
                        b.def_var(slot_val[s], fzero);
                        b.def_var(slot_tag[s], zero8);
                        b.def_var(slot_obj[s], id);
                        b.def_var(slot_list[s], zero_ptr);
                    }
                    SLOT_KIND_LIST => {
                        let lp = b.ins().load(
                            ptr_ty,
                            MemFlagsData::trusted(),
                            list_args_ptr.unwrap(),
                            (s as i32) * ptr_bytes,
                        );
                        b.def_var(slot_val[s], fzero);
                        b.def_var(slot_tag[s], zero8);
                        b.def_var(slot_obj[s], null_obj32);
                        b.def_var(slot_list[s], lp);
                    }
                    _ => {
                        b.def_var(slot_val[s], fzero);
                        b.def_var(slot_tag[s], zero8);
                        b.def_var(slot_obj[s], null_obj32);
                        b.def_var(slot_list[s], zero_ptr);
                    }
                }
            } else {
                b.def_var(slot_val[s], fzero);
                b.def_var(slot_tag[s], zero8);
                b.def_var(slot_obj[s], null_obj32);
                b.def_var(slot_list[s], zero_ptr);
            }
        }
        for d in 0..analyzed.max_stack {
            b.def_var(stack_val[d], fzero);
            b.def_var(stack_tag[d], zero8);
            b.def_var(stack_obj[d], null_obj32);
            b.def_var(stack_list[d], zero_ptr);
        }
        for d in 0..analyzed.max_ranges {
            b.def_var(r_cur[d], fzero);
            b.def_var(r_end[d], fzero);
            b.def_var(r_step[d], fone);
        }
        for d in 0..analyzed.max_iters {
            b.def_var(it_ptr[d], zero_ptr);
            b.def_var(it_len[d], zero64);
            b.def_var(it_idx[d], zero64);
        }
        for d in 0..analyzed.max_switches {
            b.def_var(sw_val[d], fzero);
            b.def_var(sw_tag[d], zero8);
            b.def_var(sw_obj[d], null_obj32);
        }
        b.ins().jump(pc_blocks[0].unwrap(), &[]);

        // --- Bailout block ---
        b.switch_to_block(bailout_block);
        let bail_code = b.ins().iconst(types::I32, JIT_BAILOUT as i64);
        b.ins().return_(&[bail_code]);

        // Helper closures for common guards, truthiness, null materialization, and inline reads.
        let require_num = |b: &mut FunctionBuilder<'_>, tag: ClifVal, bail: Block| {
            let cont = b.create_block();
            let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, tag, 0);
            b.ins().brif(is_num, cont, &[], bail, &[]);
            b.switch_to_block(cont);
        };

        let require_both_num =
            |b: &mut FunctionBuilder<'_>, t1: ClifVal, t2: ClifVal, bail: Block| {
                let cont = b.create_block();
                let both = b.ins().band(t1, t2);
                let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, both, 0);
                b.ins().brif(is_num, cont, &[], bail, &[]);
                b.switch_to_block(cont);
            };

        let emit_truthy_num = |b: &mut FunctionBuilder<'_>, val: ClifVal, tag: ClifVal| -> ClifVal {
            let fz = b.ins().f32const(0.0);
            let nonzero = b.ins().fcmp(FloatCC::NotEqual, val, fz);
            let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, tag, 0);
            b.ins().band(is_num, nonzero)
        };

        let emit_dm_eq_num = |b: &mut FunctionBuilder<'_>,
                              lv: ClifVal,
                              lt: ClifVal,
                              rv: ClifVal,
                              rt: ClifVal|
         -> ClifVal {
            let any_t = b.ins().bor(lt, rt);
            let both_null = b.ins().icmp_imm_s(IntCC::Equal, any_t, 0);
            let both_t = b.ins().band(lt, rt);
            let both_num = b.ins().icmp_imm_s(IntCC::NotEqual, both_t, 0);
            let f_eq = b.ins().fcmp(FloatCC::Equal, lv, rv);
            let num_eq = b.ins().band(both_num, f_eq);
            b.ins().bor(both_null, num_eq)
        };

        let emit_write_null_all = |b: &mut FunctionBuilder<'_>, d: usize| {
            let fz = b.ins().f32const(0.0);
            let z8 = b.ins().iconst(types::I8, 0);
            let no32 = b.ins().iconst(types::I32, NULL_OBJ_ID as i64);
            let zp = b.ins().iconst(ptr_ty, 0);
            b.def_var(stack_val[d], fz);
            b.def_var(stack_tag[d], z8);
            b.def_var(stack_obj[d], no32);
            b.def_var(stack_list[d], zp);
        };

        // Emit inline paged-ObjTable lookup: branches to `found_blk` (with `obj_ptr` defined)
        // or `miss_blk` (if null/deleted/out-of-range page).
        let emit_lookup_obj_ptr = |b: &mut FunctionBuilder<'_>,
                                   obj_id: ClifVal,
                                   miss_blk: Block|
         -> ClifVal {
            let check_page_blk = b.create_block();
            let load_obj_blk = b.create_block();
            let found_blk = b.create_block();

            let id64 = b.ins().uextend(types::I64, obj_id);
            let page_idx = b.ins().ushr_imm_u(id64, OBJ_PAGE_SHIFT);
            let pages_len = b.use_var(obj_pages_len_var);
            let in_pages = b.ins().icmp(IntCC::UnsignedLessThan, page_idx, pages_len);
            b.ins().brif(in_pages, check_page_blk, &[], miss_blk, &[]);

            b.switch_to_block(check_page_blk);
            let pages_ptr = b.use_var(obj_pages_ptr_var);
            let page_byte_off = b.ins().ishl_imm_u(page_idx, 3);
            let page_slot_ptr = b.ins().iadd(pages_ptr, page_byte_off);
            let page_ptr = b
                .ins()
                .load(ptr_ty, MemFlagsData::trusted(), page_slot_ptr, 0);
            let page_ok = b.ins().icmp_imm_s(IntCC::NotEqual, page_ptr, 0);
            b.ins().brif(page_ok, load_obj_blk, &[], miss_blk, &[]);

            b.switch_to_block(load_obj_blk);
            let slot_idx = b.ins().band_imm_s(id64, OBJ_PAGE_MASK);
            let obj_byte_off = b.ins().ishl_imm_u(slot_idx, 3);
            let obj_slot_ptr = b.ins().iadd(page_ptr, obj_byte_off);
            let obj_ptr = b
                .ins()
                .load(ptr_ty, MemFlagsData::trusted(), obj_slot_ptr, 0);
            let obj_ok = b.ins().icmp_imm_s(IntCC::NotEqual, obj_ptr, 0);
            b.ins().brif(obj_ok, found_blk, &[], miss_blk, &[]);

            b.switch_to_block(found_blk);
            obj_ptr
        };

        // Emit inline 2-way polymorphic paged-ObjTable + VarStore numeric/null field read
        // for both `FieldIC`-backed ops and `Op::LoadInstanceVar`.
        let emit_read_field_inline = |b: &mut FunctionBuilder<'_>,
                                      obj_id: ClifVal,
                                      cache_idx: u32,
                                      slow_kind: FieldSlowKind|
         -> (ClifVal, ClifVal) {
            let slow_blk = b.create_block();
            let check_e1_blk = b.create_block();
            let done_blk = b.create_block();

            let obj_ptr = emit_lookup_obj_ptr(b, obj_id, slow_blk);

            let mono_base = b.use_var(mono_caches_ptr_var);
            let site_ptr = b
                .ins()
                .iadd_imm_s(mono_base, (cache_idx as i64) * site_stride);
            let obj_layout =
                b.ins()
                    .load(ptr_ty, MemFlagsData::trusted(), obj_ptr, off_obj_own_layout);
            let obj_ty = b
                .ins()
                .load(types::I32, MemFlagsData::trusted(), obj_ptr, off_obj_ty);
            let obj_kind = b
                .ins()
                .load(types::I8, MemFlagsData::trusted(), obj_ptr, off_obj_kind);

            let emit_probe_entry = |b: &mut FunctionBuilder<'_>,
                                    cache_ptr: ClifVal,
                                    miss_blk: Block| {
                let cached_layout =
                    b.ins()
                        .load(ptr_ty, MemFlagsData::trusted(), cache_ptr, off_mc_layout);
                let layout_eq = b.ins().icmp(IntCC::Equal, obj_layout, cached_layout);
                let meta_blk = b.create_block();
                b.ins().brif(layout_eq, meta_blk, &[], miss_blk, &[]);

                b.switch_to_block(meta_blk);
                let cached_ty =
                    b.ins()
                        .load(types::I32, MemFlagsData::trusted(), cache_ptr, off_mc_ty);
                let ty_eq = b.ins().icmp(IntCC::Equal, obj_ty, cached_ty);
                let cached_kind =
                    b.ins()
                        .load(types::I8, MemFlagsData::trusted(), cache_ptr, off_mc_kind);
                let kind_eq = b.ins().icmp(IntCC::Equal, obj_kind, cached_kind);
                let meta_ok = b.ins().band(ty_eq, kind_eq);
                let mode_blk = b.create_block();
                b.ins().brif(meta_ok, mode_blk, &[], miss_blk, &[]);

                b.switch_to_block(mode_blk);
                let mode = b
                    .ins()
                    .load(types::I8, MemFlagsData::trusted(), cache_ptr, off_mc_mode);
                let is_own = b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, mode, MONO_MODE_OWN as i64);
                let own_blk = b.create_block();
                let def_blk = b.create_block();
                b.ins().brif(is_own, own_blk, &[], def_blk, &[]);

                b.switch_to_block(own_blk);
                if let Some((tag_off, num_tag, f32_off, null_tag_opt)) = val_layout {
                    let vals_ptr =
                        b.ins()
                            .load(ptr_ty, MemFlagsData::trusted(), obj_ptr, off_obj_own_vals);
                    let val_off32 = b.ins().load(
                        types::I32,
                        MemFlagsData::trusted(),
                        cache_ptr,
                        off_mc_val_off,
                    );
                    let val_off = b.ins().uextend(ptr_ty, val_off32);
                    let val_ptr = b.ins().iadd(vals_ptr, val_off);
                    let vtag = b.ins().load(
                        types::I8,
                        MemFlagsData::trusted(),
                        val_ptr,
                        tag_off as i32,
                    );
                    let is_num_tag = b.ins().icmp_imm_s(IntCC::Equal, vtag, num_tag as i64);
                    let load_num_blk = b.create_block();
                    let non_num_blk = if null_tag_opt.is_some() {
                        b.create_block()
                    } else {
                        slow_blk
                    };
                    b.ins()
                        .brif(is_num_tag, load_num_blk, &[], non_num_blk, &[]);

                    b.switch_to_block(load_num_blk);
                    let own_num = b.ins().load(
                        types::F32,
                        MemFlagsData::trusted(),
                        val_ptr,
                        f32_off as i32,
                    );
                    let o8 = b.ins().iconst(types::I8, 1);
                    b.def_var(field_tmp_val, own_num);
                    b.def_var(field_tmp_tag, o8);
                    b.ins().jump(done_blk, &[]);

                    if let Some(null_tag) = null_tag_opt {
                        b.switch_to_block(non_num_blk);
                        let is_null_tag = b.ins().icmp_imm_s(IntCC::Equal, vtag, null_tag as i64);
                        let null_ok_blk = b.create_block();
                        b.ins().brif(is_null_tag, null_ok_blk, &[], slow_blk, &[]);
                        b.switch_to_block(null_ok_blk);
                        let fz = b.ins().f32const(0.0);
                        let z8 = b.ins().iconst(types::I8, 0);
                        b.def_var(field_tmp_val, fz);
                        b.def_var(field_tmp_tag, z8);
                        b.ins().jump(done_blk, &[]);
                    }
                } else {
                    b.ins().jump(slow_blk, &[]);
                }

                b.switch_to_block(def_blk);
                let obj_defs =
                    b.ins()
                        .load(ptr_ty, MemFlagsData::trusted(), obj_ptr, off_obj_defaults);
                let cached_defs =
                    b.ins()
                        .load(ptr_ty, MemFlagsData::trusted(), cache_ptr, off_mc_defaults);
                let defs_eq = b.ins().icmp(IntCC::Equal, obj_defs, cached_defs);
                let load_def_blk = b.create_block();
                b.ins().brif(defs_eq, load_def_blk, &[], miss_blk, &[]);

                b.switch_to_block(load_def_blk);
                let is_def_num = b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, mode, MONO_MODE_DEFAULT_NUM as i64);
                let raw_def_num = b.ins().load(
                    types::F32,
                    MemFlagsData::trusted(),
                    cache_ptr,
                    off_mc_val_off,
                );
                let fz = b.ins().f32const(0.0);
                let o8 = b.ins().iconst(types::I8, 1);
                let z8 = b.ins().iconst(types::I8, 0);
                let def_val = b.ins().select(is_def_num, raw_def_num, fz);
                let def_tag = b.ins().select(is_def_num, o8, z8);
                b.def_var(field_tmp_val, def_val);
                b.def_var(field_tmp_tag, def_tag);
                b.ins().jump(done_blk, &[]);
            };

            emit_probe_entry(b, site_ptr, check_e1_blk);

            b.switch_to_block(check_e1_blk);
            let e1_ptr = b.ins().iadd_imm_s(site_ptr, entry_stride);
            emit_probe_entry(b, e1_ptr, slow_blk);

            b.switch_to_block(slow_blk);
            let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
            let call = match slow_kind {
                FieldSlowKind::FieldIC(ic) => {
                    let ic_val = b.ins().iconst(types::I32, ic as i64);
                    b.ins()
                        .call(fn_read_field, &[ctx_ptr, obj_id, ic_val, out_addr])
                }
                FieldSlowKind::InstanceVar(si, ci) => {
                    let si_val = b.ins().iconst(types::I32, si as i64);
                    let ci_val = b.ins().iconst(types::I32, ci as i64);
                    b.ins()
                        .call(fn_read_inst, &[ctx_ptr, obj_id, si_val, ci_val, out_addr])
                }
            };
            let kind_code = b.inst_results(call)[0];
            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, kind_code, 0);
            let slow_ok_blk = b.create_block();
            b.ins().brif(ok_flag, slow_ok_blk, &[], bailout_block, &[]);

            b.switch_to_block(slow_ok_blk);
            let is_num = b.ins().icmp_imm_s(IntCC::Equal, kind_code, 1);
            let slow_num = b
                .ins()
                .load(types::F32, MemFlagsData::trusted(), out_addr, 0);
            let fz = b.ins().f32const(0.0);
            let o8 = b.ins().iconst(types::I8, 1);
            let z8 = b.ins().iconst(types::I8, 0);
            let sval = b.ins().select(is_num, slow_num, fz);
            let stag = b.ins().select(is_num, o8, z8);
            b.def_var(field_tmp_val, sval);
            b.def_var(field_tmp_tag, stag);
            b.ins().jump(done_blk, &[]);

            b.switch_to_block(done_blk);
            (b.use_var(field_tmp_val), b.use_var(field_tmp_tag))
        };

        // Emit inline turf `x`/`y`/`z` read, falling back to `jit_read_coord_field` for
        // movable atoms, areas, and plain datums.
        let emit_read_coord_inline =
            |b: &mut FunctionBuilder<'_>, obj_id: ClifVal, coord_idx: u32| -> (ClifVal, ClifVal) {
                let slow_blk = b.create_block();
                let turf_blk = b.create_block();
                let done_blk = b.create_block();

                let obj_ptr = emit_lookup_obj_ptr(b, obj_id, slow_blk);
                let obj_kind = b
                    .ins()
                    .load(types::I8, MemFlagsData::trusted(), obj_ptr, off_obj_kind);
                let is_turf = b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, obj_kind, Kind::Turf as i64);
                b.ins().brif(is_turf, turf_blk, &[], slow_blk, &[]);

                b.switch_to_block(turf_blk);
                let coord_i32 = b.ins().load(
                    types::I32,
                    MemFlagsData::trusted(),
                    obj_ptr,
                    off_obj_xyz + (coord_idx as i32) * 4,
                );
                let coord_f32 = b.ins().fcvt_from_sint(types::F32, coord_i32);
                let o8 = b.ins().iconst(types::I8, 1);
                b.def_var(field_tmp_val, coord_f32);
                b.def_var(field_tmp_tag, o8);
                b.ins().jump(done_blk, &[]);

                b.switch_to_block(slow_blk);
                let c_val = b.ins().iconst(types::I32, coord_idx as i64);
                let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                let call = b
                    .ins()
                    .call(fn_read_coord, &[ctx_ptr, obj_id, c_val, out_addr]);
                let kind_code = b.inst_results(call)[0];
                let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, kind_code, 0);
                let slow_ok_blk = b.create_block();
                b.ins().brif(ok_flag, slow_ok_blk, &[], bailout_block, &[]);

                b.switch_to_block(slow_ok_blk);
                let is_num = b.ins().icmp_imm_s(IntCC::Equal, kind_code, 1);
                let slow_num = b
                    .ins()
                    .load(types::F32, MemFlagsData::trusted(), out_addr, 0);
                let fz = b.ins().f32const(0.0);
                let o8 = b.ins().iconst(types::I8, 1);
                let z8 = b.ins().iconst(types::I8, 0);
                let sval = b.ins().select(is_num, slow_num, fz);
                let stag = b.ins().select(is_num, o8, z8);
                b.def_var(field_tmp_val, sval);
                b.def_var(field_tmp_tag, stag);
                b.ins().jump(done_blk, &[]);

                b.switch_to_block(done_blk);
                (b.use_var(field_tmp_val), b.use_var(field_tmp_tag))
            };

        // Emit inline `istype(obj_id, expected_ty)` with fast exact-type check + subtype helper.
        let emit_istype_obj_path =
            |b: &mut FunctionBuilder<'_>, obj_id: ClifVal, expected_ty: u32| -> ClifVal {
                let done_blk = b.create_block();
                let check_blk = b.create_block();
                let slow_blk = b.create_block();
                let fz = b.ins().f32const(0.0);
                let f1 = b.ins().f32const(1.0);
                b.def_var(field_tmp_val, fz);

                let is_null = b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, obj_id, NULL_OBJ_ID as i64);
                b.ins().brif(is_null, done_blk, &[], check_blk, &[]);

                b.switch_to_block(check_blk);
                let obj_ptr = emit_lookup_obj_ptr(b, obj_id, slow_blk);
                let obj_kind = b
                    .ins()
                    .load(types::I8, MemFlagsData::trusted(), obj_ptr, off_obj_kind);
                let is_app = b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, obj_kind, Kind::Appearance as i64);
                let not_app_blk = b.create_block();
                b.ins().brif(is_app, done_blk, &[], not_app_blk, &[]);

                b.switch_to_block(not_app_blk);
                if ty_dm_filter_idx != Some(expected_ty) {
                    let obj_ty = b
                        .ins()
                        .load(types::I32, MemFlagsData::trusted(), obj_ptr, off_obj_ty);
                    let exact = b.ins().icmp_imm_s(IntCC::Equal, obj_ty, expected_ty as i64);
                    let hit_blk = b.create_block();
                    b.ins().brif(exact, hit_blk, &[], slow_blk, &[]);

                    b.switch_to_block(hit_blk);
                    b.def_var(field_tmp_val, f1);
                    b.ins().jump(done_blk, &[]);
                } else {
                    b.ins().jump(slow_blk, &[]);
                }

                b.switch_to_block(slow_blk);
                let ty_val = b.ins().iconst(types::I32, expected_ty as i64);
                let call = b.ins().call(fn_istype_obj, &[ctx_ptr, obj_id, ty_val]);
                let res = b.inst_results(call)[0];
                let hit = b.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                let out = b.ins().select(hit, f1, fz);
                b.def_var(field_tmp_val, out);
                b.ins().jump(done_blk, &[]);

                b.switch_to_block(done_blk);
                b.use_var(field_tmp_val)
            };

        let emit_istype_list_path =
            |b: &mut FunctionBuilder<'_>, list_ptr: ClifVal, expected_ty: u32| -> ClifVal {
                let ty_val = b.ins().iconst(types::I32, expected_ty as i64);
                let call = b.ins().call(fn_istype_list, &[ctx_ptr, list_ptr, ty_val]);
                let res = b.inst_results(call)[0];
                let bad = b.ins().icmp_imm_s(IntCC::SignedLessThan, res, 0);
                let ok_blk = b.create_block();
                b.ins().brif(bad, bailout_block, &[], ok_blk, &[]);
                b.switch_to_block(ok_blk);
                let hit = b.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                let f1 = b.ins().f32const(1.0);
                let f0 = b.ins().f32const(0.0);
                b.ins().select(hit, f1, f0)
            };

        // Emit inline ObjTable kind lookup (`Kind as i32`, or `-1` if null/deleted).
        let emit_load_obj_kind = |b: &mut FunctionBuilder<'_>, obj_id: ClifVal| -> ClifVal {
            let done_blk = b.create_block();
            let check_blk = b.create_block();
            let slow_blk = b.create_block();
            let neg1 = b.ins().iconst(types::I32, -1);
            b.def_var(tmp_i32_var, neg1);

            let is_null = b
                .ins()
                .icmp_imm_s(IntCC::Equal, obj_id, NULL_OBJ_ID as i64);
            b.ins().brif(is_null, done_blk, &[], check_blk, &[]);

            b.switch_to_block(check_blk);
            let obj_ptr = emit_lookup_obj_ptr(b, obj_id, slow_blk);
            let k8 = b
                .ins()
                .load(types::I8, MemFlagsData::trusted(), obj_ptr, off_obj_kind);
            let k32 = b.ins().uextend(types::I32, k8);
            b.def_var(tmp_i32_var, k32);
            b.ins().jump(done_blk, &[]);

            b.switch_to_block(slow_blk);
            let call = b.ins().call(fn_obj_kind, &[ctx_ptr, obj_id]);
            let sk = b.inst_results(call)[0];
            b.def_var(tmp_i32_var, sk);
            b.ins().jump(done_blk, &[]);

            b.switch_to_block(done_blk);
            b.use_var(tmp_i32_var)
        };

        // Emit exact BYOND 24-bit bitwise op for two `f32` operands (bails on out-of-i32 saturation).
        let emit_bit_binop =
            |b: &mut FunctionBuilder<'_>, op_kind: Op, a: ClifVal, r: ClifVal| -> ClifVal {
                let shift = matches!(op_kind, Op::LShift | Op::RShift);
                let ia64 = b.ins().fcvt_to_sint_sat(types::I64, a);
                let ib64 = b.ins().fcvt_to_sint_sat(types::I64, r);
                let mut biased = b.ins().iadd_imm_s(ia64, 1 << 31);
                if !shift {
                    let biased_r = b.ins().iadd_imm_s(ib64, 1 << 31);
                    biased = b.ins().bor(biased, biased_r);
                }
                let out_of_range = b.ins().ushr_imm_u(biased, 32);
                let cont = b.create_block();
                b.ins().brif(out_of_range, bailout_block, &[], cont, &[]);
                b.switch_to_block(cont);
                let ia = b.ins().ireduce(types::I32, ia64);
                let ia = b.ins().band_imm_s(ia, 0xFF_FFFF);
                let res = if shift {
                    let fz = b.ins().f32const(0.0);
                    let f_u32_max = b.ins().f32const(u32::MAX as f32);
                    let gt_zero = b.ins().fcmp(FloatCC::GreaterThan, r, fz);
                    let le_max = b.ins().fcmp(FloatCC::LessThanOrEqual, r, f_u32_max);
                    let ib32 = b.ins().ireduce(types::I32, ib64);
                    let mod32 = b.ins().band_imm_s(ib32, 31);
                    let c31 = b.ins().iconst(types::I32, 31);
                    let c0 = b.ins().iconst(types::I32, 0);
                    let pos_count = b.ins().select(le_max, mod32, c31);
                    let count = b.ins().select(gt_zero, pos_count, c0);
                    if matches!(op_kind, Op::LShift) {
                        let sh = b.ins().ishl(ia, count);
                        b.ins().band_imm_s(sh, 0xFF_FFFF)
                    } else {
                        b.ins().sshr(ia, count)
                    }
                } else {
                    let ib = b.ins().ireduce(types::I32, ib64);
                    let ib = b.ins().band_imm_s(ib, 0xFF_FFFF);
                    match op_kind {
                        Op::BitAnd => b.ins().band(ia, ib),
                        Op::BitOr => b.ins().bor(ia, ib),
                        _ => b.ins().bxor(ia, ib),
                    }
                };
                b.ins().fcvt_from_sint(types::F32, res)
            };

        let emit_int24 = |b: &mut FunctionBuilder<'_>, v: ClifVal| -> ClifVal {
            let i64v = b.ins().fcvt_to_sint_sat(types::I64, v);
            let biased = b.ins().iadd_imm_s(i64v, 1 << 31);
            let out_of_range = b.ins().ushr_imm_u(biased, 32);
            let cont = b.create_block();
            b.ins().brif(out_of_range, bailout_block, &[], cont, &[]);
            b.switch_to_block(cont);
            let i32v = b.ins().ireduce(types::I32, i64v);
            let masked = b.ins().band_imm_s(i32v, 0xFF_FFFF);
            b.ins().fcvt_from_sint(types::F32, masked)
        };

        let emit_stack_truthy =
            |b: &mut FunctionBuilder<'_>, d: usize, kind: ValKind| -> ClifVal {
                match kind {
                    ValKind::Null => b.ins().iconst(types::I8, 0),
                    ValKind::Path(_) => b.ins().iconst(types::I8, 1),
                    ValKind::NumOrNull => {
                        let v = b.use_var(stack_val[d]);
                        let t = b.use_var(stack_tag[d]);
                        emit_truthy_num(b, v, t)
                    }
                    ValKind::Obj => {
                        let id = b.use_var(stack_obj[d]);
                        b.ins()
                            .icmp_imm_s(IntCC::NotEqual, id, NULL_OBJ_ID as i64)
                    }
                    ValKind::List => {
                        let lp = b.use_var(stack_list[d]);
                        b.ins().icmp_imm_s(IntCC::NotEqual, lp, 0)
                    }
                }
            };

        let emit_dm_eq_values = |b: &mut FunctionBuilder<'_>,
                                 ld: usize,
                                 lk: ValKind,
                                 rd: usize,
                                 rk: ValKind|
         -> ClifVal {
            match (lk, rk) {
                (ValKind::Null, ValKind::Null) => b.ins().iconst(types::I8, 1),
                (ValKind::Path(a), ValKind::Path(r)) => {
                    b.ins().iconst(types::I8, i64::from(a == r))
                }
                (ValKind::NumOrNull, ValKind::NumOrNull) => {
                    let lv = b.use_var(stack_val[ld]);
                    let lt = b.use_var(stack_tag[ld]);
                    let rv = b.use_var(stack_val[rd]);
                    let rt = b.use_var(stack_tag[rd]);
                    emit_dm_eq_num(b, lv, lt, rv, rt)
                }
                (ValKind::NumOrNull, ValKind::Null) => {
                    let lt = b.use_var(stack_tag[ld]);
                    b.ins().icmp_imm_s(IntCC::Equal, lt, 0)
                }
                (ValKind::Null, ValKind::NumOrNull) => {
                    let rt = b.use_var(stack_tag[rd]);
                    b.ins().icmp_imm_s(IntCC::Equal, rt, 0)
                }
                (ValKind::Obj, ValKind::Obj) => {
                    let a = b.use_var(stack_obj[ld]);
                    let r = b.use_var(stack_obj[rd]);
                    b.ins().icmp(IntCC::Equal, a, r)
                }
                (ValKind::Obj, ValKind::Null) => {
                    let a = b.use_var(stack_obj[ld]);
                    b.ins().icmp_imm_s(IntCC::Equal, a, NULL_OBJ_ID as i64)
                }
                (ValKind::Null, ValKind::Obj) => {
                    let r = b.use_var(stack_obj[rd]);
                    b.ins().icmp_imm_s(IntCC::Equal, r, NULL_OBJ_ID as i64)
                }
                (ValKind::List, ValKind::List) => {
                    let a = b.use_var(stack_list[ld]);
                    let r = b.use_var(stack_list[rd]);
                    b.ins().icmp(IntCC::Equal, a, r)
                }
                (ValKind::List, ValKind::Null) => {
                    let a = b.use_var(stack_list[ld]);
                    b.ins().icmp_imm_s(IntCC::Equal, a, 0)
                }
                (ValKind::Null, ValKind::List) => {
                    let r = b.use_var(stack_list[rd]);
                    b.ins().icmp_imm_s(IntCC::Equal, r, 0)
                }
                (ValKind::NumOrNull, ValKind::Obj) => {
                    let lt = b.use_var(stack_tag[ld]);
                    let r = b.use_var(stack_obj[rd]);
                    let ln = b.ins().icmp_imm_s(IntCC::Equal, lt, 0);
                    let rn = b.ins().icmp_imm_s(IntCC::Equal, r, NULL_OBJ_ID as i64);
                    b.ins().band(ln, rn)
                }
                (ValKind::Obj, ValKind::NumOrNull) => {
                    let l = b.use_var(stack_obj[ld]);
                    let rt = b.use_var(stack_tag[rd]);
                    let ln = b.ins().icmp_imm_s(IntCC::Equal, l, NULL_OBJ_ID as i64);
                    let rn = b.ins().icmp_imm_s(IntCC::Equal, rt, 0);
                    b.ins().band(ln, rn)
                }
                (ValKind::NumOrNull, ValKind::List) => {
                    let lt = b.use_var(stack_tag[ld]);
                    let r = b.use_var(stack_list[rd]);
                    let ln = b.ins().icmp_imm_s(IntCC::Equal, lt, 0);
                    let rn = b.ins().icmp_imm_s(IntCC::Equal, r, 0);
                    b.ins().band(ln, rn)
                }
                (ValKind::List, ValKind::NumOrNull) => {
                    let l = b.use_var(stack_list[ld]);
                    let rt = b.use_var(stack_tag[rd]);
                    let ln = b.ins().icmp_imm_s(IntCC::Equal, l, 0);
                    let rn = b.ins().icmp_imm_s(IntCC::Equal, rt, 0);
                    b.ins().band(ln, rn)
                }
                (ValKind::Obj, ValKind::List) => {
                    let l = b.use_var(stack_obj[ld]);
                    let r = b.use_var(stack_list[rd]);
                    let ln = b.ins().icmp_imm_s(IntCC::Equal, l, NULL_OBJ_ID as i64);
                    let rn = b.ins().icmp_imm_s(IntCC::Equal, r, 0);
                    b.ins().band(ln, rn)
                }
                (ValKind::List, ValKind::Obj) => {
                    let l = b.use_var(stack_list[ld]);
                    let r = b.use_var(stack_obj[rd]);
                    let ln = b.ins().icmp_imm_s(IntCC::Equal, l, 0);
                    let rn = b.ins().icmp_imm_s(IntCC::Equal, r, NULL_OBJ_ID as i64);
                    b.ins().band(ln, rn)
                }
                _ => b.ins().iconst(types::I8, 0),
            }
        };

        // --- Translate reachable bytecode blocks ---
        let mut terminated = true;
        for pc in 0..n {
            let Some(ref entry_st) = analyzed.entry_states[pc] else {
                continue;
            };
            if let Some(blk) = pc_blocks[pc] {
                if !terminated {
                    b.ins().jump(blk, &[]);
                }
                b.switch_to_block(blk);
                terminated = false;
            } else if terminated {
                continue;
            }

            let op = canonical_op(ops[pc]);
            let sp = entry_st.stack.len();
            let rdepth = entry_st.range_depth;
            let idepth = entry_st.iter_depth;
            let swdepth = entry_st.switch_stack.len();
            let next_pc = pc + 1;

            let push_num = |b: &mut FunctionBuilder<'_>, d: usize, v: ClifVal| {
                let o8 = b.ins().iconst(types::I8, 1);
                b.def_var(stack_val[d], v);
                b.def_var(stack_tag[d], o8);
            };
            let push_val_tag = |b: &mut FunctionBuilder<'_>, d: usize, v: ClifVal, t: ClifVal| {
                b.def_var(stack_val[d], v);
                b.def_var(stack_tag[d], t);
            };
            let read_num_or_null = |b: &mut FunctionBuilder<'_>, d: usize, k: ValKind| -> (ClifVal, ClifVal) {
                match k {
                    ValKind::Null => (b.ins().f32const(0.0), b.ins().iconst(types::I8, 0)),
                    _ => (b.use_var(stack_val[d]), b.use_var(stack_tag[d])),
                }
            };
            let read_obj_or_null = |b: &mut FunctionBuilder<'_>, d: usize, k: ValKind| -> ClifVal {
                match k {
                    ValKind::Null => b.ins().iconst(types::I32, NULL_OBJ_ID as i64),
                    _ => b.use_var(stack_obj[d]),
                }
            };
            let read_list_or_null = |b: &mut FunctionBuilder<'_>, d: usize, k: ValKind| -> ClifVal {
                match k {
                    ValKind::Null => b.ins().iconst(ptr_ty, 0),
                    _ => b.use_var(stack_list[d]),
                }
            };

            match op {
                Op::SavefileCheck(not_sf_pc) => {
                    b.ins().jump(pc_blocks[not_sf_pc as usize].unwrap(), &[]);
                    terminated = true;
                }
                Op::LoadNull => {
                    emit_write_null_all(&mut b, sp);
                }
                Op::LoadNum(num) => {
                    let v = b.ins().f32const(num);
                    push_num(&mut b, sp, v);
                }
                Op::LoadConst(ci) => match cp.consts[ci as usize] {
                    ConstVal::Path(_) => {}
                    ConstVal::As(bits) => {
                        let v = b.ins().f32const(bits);
                        push_num(&mut b, sp, v);
                    }
                    _ => unreachable!(),
                },
                Op::LoadSrc => {
                    let id = b.use_var(src_obj_var);
                    b.def_var(stack_obj[sp], id);
                }
                Op::LoadGlobal(si) => {
                    let si_val = b.ins().iconst(types::I32, si as i64);
                    let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                    let call = b.ins().call(fn_read_global, &[ctx_ptr, si_val, out_addr]);
                    let kind_code = b.inst_results(call)[0];
                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, kind_code, 0);
                    let cont = b.create_block();
                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                    b.switch_to_block(cont);
                    let is_num = b.ins().icmp_imm_s(IntCC::Equal, kind_code, 1);
                    let loaded = b
                        .ins()
                        .load(types::F32, MemFlagsData::trusted(), out_addr, 0);
                    let fz = b.ins().f32const(0.0);
                    let v = b.ins().select(is_num, loaded, fz);
                    let o8 = b.ins().iconst(types::I8, 1);
                    let z8 = b.ins().iconst(types::I8, 0);
                    let tag = b.ins().select(is_num, o8, z8);
                    push_val_tag(&mut b, sp, v, tag);
                }
                Op::LoadDot => {
                    let v = b.use_var(dot_val);
                    let t = b.use_var(dot_tag);
                    push_val_tag(&mut b, sp, v, t);
                }
                Op::StoreDot | Op::StoreDotPop => {
                    let (v, t) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    b.def_var(dot_val, v);
                    b.def_var(dot_tag, t);
                }
                Op::LoadSlot(s) | Op::LoadSlotRoot(s) => {
                    let idx = s as usize;
                    match analyzed.slot_kinds[idx] {
                        SLOT_KIND_NUM => {
                            let v = b.use_var(slot_val[idx]);
                            let t = b.use_var(slot_tag[idx]);
                            push_val_tag(&mut b, sp, v, t);
                        }
                        SLOT_KIND_OBJ => {
                            let id = b.use_var(slot_obj[idx]);
                            b.def_var(stack_obj[sp], id);
                        }
                        SLOT_KIND_LIST => {
                            let lp = b.use_var(slot_list[idx]);
                            b.def_var(stack_list[sp], lp);
                        }
                        _ => unreachable!(),
                    }
                }
                Op::StoreSlot(s) | Op::InitSlot(s) | Op::StoreSlotKeep(s) => {
                    let idx = s as usize;
                    let src_k = entry_st.stack[sp - 1];
                    match analyzed.slot_kinds[idx] {
                        SLOT_KIND_NUM => {
                            let (v, t) = read_num_or_null(&mut b, sp - 1, src_k);
                            b.def_var(slot_val[idx], v);
                            b.def_var(slot_tag[idx], t);
                        }
                        SLOT_KIND_OBJ => {
                            let id = read_obj_or_null(&mut b, sp - 1, src_k);
                            b.def_var(slot_obj[idx], id);
                        }
                        SLOT_KIND_LIST => {
                            let lp = read_list_or_null(&mut b, sp - 1, src_k);
                            b.def_var(slot_list[idx], lp);
                        }
                        _ => unreachable!(),
                    }
                }
                Op::IncrSlot(s, delta) | Op::IncrSlotPop(s, delta) => {
                    let idx = s as usize;
                    let t = b.use_var(slot_tag[idx]);
                    require_num(&mut b, t, bailout_block);
                    let old = b.use_var(slot_val[idx]);
                    let step = b.ins().f32const(if delta > 0 { 1.0 } else { -1.0 });
                    let new_v = b.ins().fadd(old, step);
                    b.def_var(slot_val[idx], new_v);
                    if matches!(op, Op::IncrSlot(..)) {
                        push_num(&mut b, sp, if delta.abs() == 1 { new_v } else { old });
                    }
                }
                Op::SlotAddConst(s, k) => {
                    let idx = s as usize;
                    let old = b.use_var(slot_val[idx]);
                    let t = b.use_var(slot_tag[idx]);
                    let rhs = b.ins().f32const(k as f32);
                    let added = b.ins().fadd(old, rhs);
                    let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, t, 0);
                    let res = b.ins().select(is_num, added, rhs);
                    let o8 = b.ins().iconst(types::I8, 1);
                    b.def_var(slot_val[idx], res);
                    b.def_var(slot_tag[idx], o8);
                }
                Op::SlotAddNum(s) | Op::SlotSubNum(s) => {
                    let idx = s as usize;
                    let add = matches!(op, Op::SlotAddNum(_));
                    let (rv, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_num(&mut b, rt, bailout_block);
                    let old = b.use_var(slot_val[idx]);
                    let lt = b.use_var(slot_tag[idx]);
                    let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, lt, 0);
                    let res = if add {
                        let sum = b.ins().fadd(old, rv);
                        b.ins().select(is_num, sum, rv)
                    } else {
                        let diff = b.ins().fsub(old, rv);
                        let neg = b.ins().fneg(rv);
                        b.ins().select(is_num, diff, neg)
                    };
                    let o8 = b.ins().iconst(types::I8, 1);
                    b.def_var(slot_val[idx], res);
                    b.def_var(slot_tag[idx], o8);
                }
                Op::SlotCompound(packed) => {
                    let (idx, aop) = unpack_slot_op(packed);
                    let (rv, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let old = b.use_var(slot_val[idx]);
                    let lt = b.use_var(slot_tag[idx]);
                    let fz = b.ins().f32const(0.0);
                    let o8 = b.ins().iconst(types::I8, 1);
                    let (res_v, res_t) = match aop {
                        AssignOp::Assign | AssignOp::AssignInto => (rv, rt),
                        AssignOp::AddAssign => {
                            // `null += rhs` returns `rhs` verbatim (null if rhs is null);
                            // `Num(a) += Num(b)` is `a + b`; `Num(a) += null` is `a + 0.0`.
                            let l_is_num = b.ins().icmp_imm_s(IntCC::NotEqual, lt, 0);
                            let sum = b.ins().fadd(old, rv);
                            let out_v = b.ins().select(l_is_num, sum, rv);
                            let out_t = b.ins().select(l_is_num, o8, rt);
                            (out_v, out_t)
                        }
                        AssignOp::SubAssign => (b.ins().fsub(old, rv), o8),
                        AssignOp::MulAssign => {
                            let both_t = b.ins().band(lt, rt);
                            let both_num = b.ins().icmp_imm_s(IntCC::NotEqual, both_t, 0);
                            let prod = b.ins().fmul(old, rv);
                            (b.ins().select(both_num, prod, fz), o8)
                        }
                        AssignOp::DivAssign => {
                            require_both_num(&mut b, lt, rt, bailout_block);
                            let is_zero = b.ins().fcmp(FloatCC::Equal, rv, fz);
                            let cont = b.create_block();
                            b.ins().brif(is_zero, bailout_block, &[], cont, &[]);
                            b.switch_to_block(cont);
                            (b.ins().fdiv(old, rv), o8)
                        }
                        AssignOp::ModAssign => {
                            require_both_num(&mut b, lt, rt, bailout_block);
                            let lim = b.ins().f32const(2147483648.0);
                            let abs_a = b.ins().fabs(old);
                            let abs_r = b.ins().fabs(rv);
                            let ok_a = b.ins().fcmp(FloatCC::LessThan, abs_a, lim);
                            let ok_r = b.ins().fcmp(FloatCC::LessThan, abs_r, lim);
                            let in_range = b.ins().band(ok_a, ok_r);
                            let ia = b.ins().fcvt_to_sint_sat(types::I64, old);
                            let ib = b.ins().fcvt_to_sint_sat(types::I64, rv);
                            let nz_b = b.ins().icmp_imm_s(IntCC::NotEqual, ib, 0);
                            let ok = b.ins().band(in_range, nz_b);
                            let cont = b.create_block();
                            b.ins().brif(ok, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let rem = b.ins().srem(ia, ib);
                            (b.ins().fcvt_from_sint(types::F32, rem), o8)
                        }
                        AssignOp::FloatModAssign => {
                            require_both_num(&mut b, lt, rt, bailout_block);
                            let is_zero = b.ins().fcmp(FloatCC::Equal, rv, fz);
                            let cont = b.create_block();
                            b.ins().brif(is_zero, bailout_block, &[], cont, &[]);
                            b.switch_to_block(cont);
                            let call = b.ins().call(fn_fmodf, &[old, rv]);
                            (b.inst_results(call)[0], o8)
                        }
                        AssignOp::BitAndAssign => {
                            let both_t = b.ins().band(lt, rt);
                            let both_num = b.ins().icmp_imm_s(IntCC::NotEqual, both_t, 0);
                            let num_blk = b.create_block();
                            let null_blk = b.create_block();
                            let done_blk = b.create_block();
                            b.ins().brif(both_num, num_blk, &[], null_blk, &[]);
                            b.switch_to_block(num_blk);
                            let r = emit_bit_binop(&mut b, Op::BitAnd, old, rv);
                            b.def_var(field_tmp_val, r);
                            b.ins().jump(done_blk, &[]);
                            b.switch_to_block(null_blk);
                            b.def_var(field_tmp_val, fz);
                            b.ins().jump(done_blk, &[]);
                            b.switch_to_block(done_blk);
                            (b.use_var(field_tmp_val), o8)
                        }
                        AssignOp::BitOrAssign | AssignOp::BitXorAssign => {
                            // BYOND 516:
                            // (Null, Num(b)) -> int24(b)
                            // (Null, Null)   -> 0.0
                            // (Num(a), Null) -> a verbatim (no int24!)
                            // (Num(a), Num(b)) -> bits::or/xor(a, b)
                            let l_is_num = b.ins().icmp_imm_s(IntCC::NotEqual, lt, 0);
                            let r_is_num = b.ins().icmp_imm_s(IntCC::NotEqual, rt, 0);
                            let l_num_blk = b.create_block();
                            let l_null_blk = b.create_block();
                            let both_blk = b.create_block();
                            let done_blk = b.create_block();
                            b.ins().brif(l_is_num, l_num_blk, &[], l_null_blk, &[]);

                            b.switch_to_block(l_num_blk);
                            b.def_var(field_tmp_val, old);
                            b.ins().brif(r_is_num, both_blk, &[], done_blk, &[]);

                            b.switch_to_block(both_blk);
                            let bop = if aop == AssignOp::BitOrAssign {
                                Op::BitOr
                            } else {
                                Op::BitXor
                            };
                            let r = emit_bit_binop(&mut b, bop, old, rv);
                            b.def_var(field_tmp_val, r);
                            b.ins().jump(done_blk, &[]);

                            b.switch_to_block(l_null_blk);
                            let r_int = emit_int24(&mut b, rv);
                            let nres = b.ins().select(r_is_num, r_int, fz);
                            b.def_var(field_tmp_val, nres);
                            b.ins().jump(done_blk, &[]);

                            b.switch_to_block(done_blk);
                            (b.use_var(field_tmp_val), o8)
                        }
                        AssignOp::LShiftAssign => {
                            let call = b.ins().call(fn_assign_shl, &[old, rv]);
                            (b.inst_results(call)[0], o8)
                        }
                        AssignOp::RShiftAssign => {
                            let call = b.ins().call(fn_assign_shr, &[old, rv]);
                            (b.inst_results(call)[0], o8)
                        }
                        _ => unreachable!(),
                    };
                    b.def_var(slot_val[idx], res_v);
                    b.def_var(slot_tag[idx], res_t);
                    push_val_tag(&mut b, sp - 1, res_v, res_t);
                }

                Op::Pop | Op::PopStmtEnd | Op::KeepExprRoot | Op::StmtEnd => {}
                Op::Stmt(_) | Op::NextStmt(_) | Op::PopNextStmt(_) => {
                    let cur_b = b.use_var(budget_var);
                    let inc_b = b.ins().iadd_imm_s(cur_b, 1);
                    b.def_var(budget_var, inc_b);
                }

                Op::LoadSlotField(s, ic) => {
                    let idx = s as usize;
                    let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                    if analyzed.slot_kinds[idx] == SLOT_KIND_LIST {
                        let lp = b.use_var(slot_list[idx]);
                        let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                        let call = b.ins().call(fn_list_len, &[lp, out_addr]);
                        let ok = b.inst_results(call)[0];
                        let cont = b.create_block();
                        let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                        b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                        b.switch_to_block(cont);
                        let loaded = b
                            .ins()
                            .load(types::F32, MemFlagsData::trusted(), out_addr, 0);
                        push_num(&mut b, sp, loaded);
                    } else {
                        let obj_id = b.use_var(slot_obj[idx]);
                        match analyzed.field_kinds[pc] {
                            FIELD_KIND_NUM => {
                                let (lv, lt) = if let Some(ci) = coord_index_for_sym(sym) {
                                    emit_read_coord_inline(&mut b, obj_id, ci)
                                } else {
                                    emit_read_field_inline(
                                        &mut b,
                                        obj_id,
                                        ic,
                                        FieldSlowKind::FieldIC(ic),
                                    )
                                };
                                push_val_tag(&mut b, sp, lv, lt);
                            }
                            FIELD_KIND_OBJ => {
                                let ic_val = b.ins().iconst(types::I32, ic as i64);
                                let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                let call = b.ins().call(
                                    fn_read_obj_field,
                                    &[ctx_ptr, obj_id, ic_val, out_addr],
                                );
                                let ok = b.inst_results(call)[0];
                                let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                let cont = b.create_block();
                                b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                b.switch_to_block(cont);
                                let loaded =
                                    b.ins().load(types::I32, MemFlagsData::trusted(), out_addr, 0);
                                b.def_var(stack_obj[sp], loaded);
                            }
                            FIELD_KIND_LIST => {
                                let ic_val = b.ins().iconst(types::I32, ic as i64);
                                let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                let call = b.ins().call(
                                    fn_read_list_field,
                                    &[ctx_ptr, obj_id, ic_val, out_addr],
                                );
                                let ok = b.inst_results(call)[0];
                                let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                let cont = b.create_block();
                                b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                b.switch_to_block(cont);
                                let loaded =
                                    b.ins().load(ptr_ty, MemFlagsData::trusted(), out_addr, 0);
                                b.def_var(stack_list[sp], loaded);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                Op::AddSlotField(s, ic) => {
                    let idx = s as usize;
                    let (top_v, top_t) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_num(&mut b, top_t, bailout_block);
                    let obj_id = b.use_var(slot_obj[idx]);
                    let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                    let (loaded_v, loaded_t) = if let Some(ci) = coord_index_for_sym(sym) {
                        emit_read_coord_inline(&mut b, obj_id, ci)
                    } else {
                        emit_read_field_inline(&mut b, obj_id, ic, FieldSlowKind::FieldIC(ic))
                    };
                    require_num(&mut b, loaded_t, bailout_block);
                    let sum = b.ins().fadd(top_v, loaded_v);
                    push_num(&mut b, sp - 1, sum);
                }
                Op::LoadSelfField(ic) => {
                    let obj_id = b.use_var(src_obj_var);
                    let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                    match analyzed.field_kinds[pc] {
                        FIELD_KIND_NUM => {
                            let (lv, lt) = if let Some(ci) = coord_index_for_sym(sym) {
                                emit_read_coord_inline(&mut b, obj_id, ci)
                            } else {
                                emit_read_field_inline(
                                    &mut b,
                                    obj_id,
                                    ic,
                                    FieldSlowKind::FieldIC(ic),
                                )
                            };
                            push_val_tag(&mut b, sp, lv, lt);
                        }
                        FIELD_KIND_OBJ => {
                            let ic_val = b.ins().iconst(types::I32, ic as i64);
                            let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                            let call = b.ins().call(
                                fn_read_obj_field,
                                &[ctx_ptr, obj_id, ic_val, out_addr],
                            );
                            let ok = b.inst_results(call)[0];
                            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                            let cont = b.create_block();
                            b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let loaded =
                                b.ins().load(types::I32, MemFlagsData::trusted(), out_addr, 0);
                            b.def_var(stack_obj[sp], loaded);
                        }
                        FIELD_KIND_LIST => {
                            let ic_val = b.ins().iconst(types::I32, ic as i64);
                            let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                            let call = b.ins().call(
                                fn_read_list_field,
                                &[ctx_ptr, obj_id, ic_val, out_addr],
                            );
                            let ok = b.inst_results(call)[0];
                            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                            let cont = b.create_block();
                            b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let loaded =
                                b.ins().load(ptr_ty, MemFlagsData::trusted(), out_addr, 0);
                            b.def_var(stack_list[sp], loaded);
                        }
                        _ => unreachable!(),
                    }
                }
                Op::LoadInstanceVar(si) => {
                    let obj_id = b.use_var(src_obj_var);
                    match analyzed.field_kinds[pc] {
                        FIELD_KIND_NUM => {
                            let cache_idx = analyzed.inst_cache_slots[pc];
                            let (lv, lt) = emit_read_field_inline(
                                &mut b,
                                obj_id,
                                cache_idx,
                                FieldSlowKind::InstanceVar(si, cache_idx),
                            );
                            push_val_tag(&mut b, sp, lv, lt);
                        }
                        FIELD_KIND_OBJ => {
                            let si_val = b.ins().iconst(types::I32, si as i64);
                            let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                            let call = b.ins().call(
                                fn_read_inst_obj,
                                &[ctx_ptr, obj_id, si_val, out_addr],
                            );
                            let ok = b.inst_results(call)[0];
                            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                            let cont = b.create_block();
                            b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let loaded =
                                b.ins().load(types::I32, MemFlagsData::trusted(), out_addr, 0);
                            b.def_var(stack_obj[sp], loaded);
                        }
                        FIELD_KIND_LIST => {
                            let si_val = b.ins().iconst(types::I32, si as i64);
                            let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                            let call = b.ins().call(
                                fn_read_inst_list,
                                &[ctx_ptr, obj_id, si_val, out_addr],
                            );
                            let ok = b.inst_results(call)[0];
                            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                            let cont = b.create_block();
                            b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let loaded =
                                b.ins().load(ptr_ty, MemFlagsData::trusted(), out_addr, 0);
                            b.def_var(stack_list[sp], loaded);
                        }
                        _ => unreachable!(),
                    }
                }
                Op::GetField(ic) => {
                    let base_k = entry_st.stack[sp - 1];
                    let sym = cp.field_ics.read(ic as usize, |x| x.sym);
                    if base_k == ValKind::Null {
                        b.ins().jump(bailout_block, &[]);
                        terminated = true;
                    } else if base_k == ValKind::List {
                        let lp = b.use_var(stack_list[sp - 1]);
                        let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                        let call = b.ins().call(fn_list_len, &[lp, out_addr]);
                        let ok = b.inst_results(call)[0];
                        let cont = b.create_block();
                        let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                        b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                        b.switch_to_block(cont);
                        let loaded = b
                            .ins()
                            .load(types::F32, MemFlagsData::trusted(), out_addr, 0);
                        push_num(&mut b, sp - 1, loaded);
                    } else {
                        let obj_id = b.use_var(stack_obj[sp - 1]);
                        match analyzed.field_kinds[pc] {
                            FIELD_KIND_NUM => {
                                let (lv, lt) = if let Some(ci) = coord_index_for_sym(sym) {
                                    emit_read_coord_inline(&mut b, obj_id, ci)
                                } else {
                                    emit_read_field_inline(
                                        &mut b,
                                        obj_id,
                                        ic,
                                        FieldSlowKind::FieldIC(ic),
                                    )
                                };
                                push_val_tag(&mut b, sp - 1, lv, lt);
                            }
                            FIELD_KIND_OBJ => {
                                let ic_val = b.ins().iconst(types::I32, ic as i64);
                                let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                let call = b.ins().call(
                                    fn_read_obj_field,
                                    &[ctx_ptr, obj_id, ic_val, out_addr],
                                );
                                let ok = b.inst_results(call)[0];
                                let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                let cont = b.create_block();
                                b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                b.switch_to_block(cont);
                                let loaded =
                                    b.ins().load(types::I32, MemFlagsData::trusted(), out_addr, 0);
                                b.def_var(stack_obj[sp - 1], loaded);
                            }
                            FIELD_KIND_LIST => {
                                let ic_val = b.ins().iconst(types::I32, ic as i64);
                                let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                let call = b.ins().call(
                                    fn_read_list_field,
                                    &[ctx_ptr, obj_id, ic_val, out_addr],
                                );
                                let ok = b.inst_results(call)[0];
                                let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                let cont = b.create_block();
                                b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                b.switch_to_block(cont);
                                let loaded =
                                    b.ins().load(ptr_ty, MemFlagsData::trusted(), out_addr, 0);
                                b.def_var(stack_list[sp - 1], loaded);
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                Op::GetIndex => {
                    let (idx_v, idx_t) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_num(&mut b, idx_t, bailout_block);
                    let lp = read_list_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                    match analyzed.field_kinds[pc] {
                        FIELD_KIND_NUM => {
                            let call = b.ins().call(fn_list_get_num, &[lp, idx_v, out_addr]);
                            let kind_code = b.inst_results(call)[0];
                            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, kind_code, 0);
                            let cont = b.create_block();
                            b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let is_num = b.ins().icmp_imm_s(IntCC::Equal, kind_code, 1);
                            let loaded = b
                                .ins()
                                .load(types::F32, MemFlagsData::trusted(), out_addr, 0);
                            let fz = b.ins().f32const(0.0);
                            let o8 = b.ins().iconst(types::I8, 1);
                            let z8 = b.ins().iconst(types::I8, 0);
                            let sval = b.ins().select(is_num, loaded, fz);
                            let stag = b.ins().select(is_num, o8, z8);
                            push_val_tag(&mut b, sp - 2, sval, stag);
                        }
                        FIELD_KIND_OBJ => {
                            let call =
                                b.ins().call(fn_list_get_obj, &[ctx_ptr, lp, idx_v, out_addr]);
                            let ok = b.inst_results(call)[0];
                            let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                            let cont = b.create_block();
                            b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                            b.switch_to_block(cont);
                            let loaded =
                                b.ins().load(types::I32, MemFlagsData::trusted(), out_addr, 0);
                            b.def_var(stack_obj[sp - 2], loaded);
                        }
                        _ => unreachable!(),
                    }
                }

                Op::Add => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_both_num(&mut b, lt, rt, bailout_block);
                    let out = b.ins().fadd(a, r);
                    push_num(&mut b, sp - 2, out);
                }
                Op::Sub => {
                    let (a, _) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let out = b.ins().fsub(a, r);
                    push_num(&mut b, sp - 2, out);
                }
                Op::Mul => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let both_t = b.ins().band(lt, rt);
                    let both_num = b.ins().icmp_imm_s(IntCC::NotEqual, both_t, 0);
                    let prod = b.ins().fmul(a, r);
                    let fz = b.ins().f32const(0.0);
                    let out = b.ins().select(both_num, prod, fz);
                    push_num(&mut b, sp - 2, out);
                }
                Op::Div => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_both_num(&mut b, lt, rt, bailout_block);
                    let fz = b.ins().f32const(0.0);
                    let is_zero = b.ins().fcmp(FloatCC::Equal, r, fz);
                    let cont = b.create_block();
                    b.ins().brif(is_zero, bailout_block, &[], cont, &[]);
                    b.switch_to_block(cont);
                    let out = b.ins().fdiv(a, r);
                    push_num(&mut b, sp - 2, out);
                }
                Op::Mod => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_both_num(&mut b, lt, rt, bailout_block);
                    let lim = b.ins().f32const(2147483648.0);
                    let abs_a = b.ins().fabs(a);
                    let abs_r = b.ins().fabs(r);
                    let ok_a = b.ins().fcmp(FloatCC::LessThan, abs_a, lim);
                    let ok_r = b.ins().fcmp(FloatCC::LessThan, abs_r, lim);
                    let in_range = b.ins().band(ok_a, ok_r);
                    let ia = b.ins().fcvt_to_sint_sat(types::I64, a);
                    let ib = b.ins().fcvt_to_sint_sat(types::I64, r);
                    let nz_b = b.ins().icmp_imm_s(IntCC::NotEqual, ib, 0);
                    let ok = b.ins().band(in_range, nz_b);
                    let cont = b.create_block();
                    b.ins().brif(ok, cont, &[], bailout_block, &[]);
                    b.switch_to_block(cont);
                    let rem = b.ins().srem(ia, ib);
                    let out = b.ins().fcvt_from_sint(types::F32, rem);
                    push_num(&mut b, sp - 2, out);
                }
                Op::Pow => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_both_num(&mut b, lt, rt, bailout_block);
                    let fz = b.ins().f32const(0.0);
                    let inf = b.ins().f32const(f32::INFINITY);
                    let a_neg = b.ins().fcmp(FloatCC::LessThan, a, fz);
                    let abs_r = b.ins().fabs(r);
                    let r_finite = b.ins().fcmp(FloatCC::LessThan, abs_r, inf);
                    let tr = b.ins().trunc(r);
                    let r_int = b.ins().fcmp(FloatCC::Equal, r, tr);
                    let valid_exp = b.ins().band(r_finite, r_int);
                    let o8 = b.ins().iconst(types::I8, 1);
                    let bad_exp = b.ins().bxor(valid_exp, o8);
                    let bad = b.ins().band(a_neg, bad_exp);
                    let cont = b.create_block();
                    b.ins().brif(bad, bailout_block, &[], cont, &[]);
                    b.switch_to_block(cont);
                    let call = b.ins().call(fn_powf, &[a, r]);
                    let out = b.inst_results(call)[0];
                    push_num(&mut b, sp - 2, out);
                }
                Op::FloatMod => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_both_num(&mut b, lt, rt, bailout_block);
                    let fz = b.ins().f32const(0.0);
                    let is_zero = b.ins().fcmp(FloatCC::Equal, r, fz);
                    let cont = b.create_block();
                    b.ins().brif(is_zero, bailout_block, &[], cont, &[]);
                    b.switch_to_block(cont);
                    let call = b.ins().call(fn_fmodf, &[a, r]);
                    let out = b.inst_results(call)[0];
                    push_num(&mut b, sp - 2, out);
                }
                Op::BitAnd | Op::BitOr | Op::BitXor | Op::LShift | Op::RShift => {
                    let (a, lt) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, rt) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    require_both_num(&mut b, lt, rt, bailout_block);
                    let out = emit_bit_binop(&mut b, op, a, r);
                    push_num(&mut b, sp - 2, out);
                }
                Op::BitNot => {
                    let (a, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let ia64 = b.ins().fcvt_to_sint_sat(types::I64, a);
                    let biased = b.ins().iadd_imm_s(ia64, 1 << 31);
                    let out_of_range = b.ins().ushr_imm_u(biased, 32);
                    let cont = b.create_block();
                    b.ins().brif(out_of_range, bailout_block, &[], cont, &[]);
                    b.switch_to_block(cont);
                    let ia = b.ins().ireduce(types::I32, ia64);
                    let not_ia = b.ins().bnot(ia);
                    let masked = b.ins().band_imm_s(not_ia, 0xFF_FFFF);
                    let out = b.ins().fcvt_from_sint(types::F32, masked);
                    push_num(&mut b, sp - 1, out);
                }
                Op::Eq | Op::NotEq => {
                    let lk = entry_st.stack[sp - 2];
                    let rk = entry_st.stack[sp - 1];
                    let eq = emit_dm_eq_values(&mut b, sp - 2, lk, sp - 1, rk);
                    let f1 = b.ins().f32const(1.0);
                    let f0 = b.ins().f32const(0.0);
                    let out = if matches!(op, Op::Eq) {
                        b.ins().select(eq, f1, f0)
                    } else {
                        b.ins().select(eq, f0, f1)
                    };
                    push_num(&mut b, sp - 2, out);
                }
                Op::Equiv | Op::NotEquiv => {
                    let lk = entry_st.stack[sp - 2];
                    let rk = entry_st.stack[sp - 1];
                    let eq = if matches!(lk, ValKind::Obj) || matches!(rk, ValKind::Obj) {
                        let a = read_obj_or_null(&mut b, sp - 2, lk);
                        let r = read_obj_or_null(&mut b, sp - 1, rk);
                        let call = b.ins().call(fn_equiv_obj, &[ctx_ptr, a, r]);
                        let res = b.inst_results(call)[0];
                        let bad = b.ins().icmp_imm_s(IntCC::SignedLessThan, res, 0);
                        let cont = b.create_block();
                        b.ins().brif(bad, bailout_block, &[], cont, &[]);
                        b.switch_to_block(cont);
                        b.ins().icmp_imm_s(IntCC::NotEqual, res, 0)
                    } else {
                        emit_dm_eq_values(&mut b, sp - 2, lk, sp - 1, rk)
                    };
                    let f1 = b.ins().f32const(1.0);
                    let f0 = b.ins().f32const(0.0);
                    let out = if matches!(op, Op::Equiv) {
                        b.ins().select(eq, f1, f0)
                    } else {
                        b.ins().select(eq, f0, f1)
                    };
                    push_num(&mut b, sp - 2, out);
                }
                Op::Less | Op::Greater | Op::LessEq | Op::GreaterEq => {
                    // Null coerces to 0.0 in DM numeric relational comparisons.
                    let (a, _) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let cc = match op {
                        Op::Less => FloatCC::LessThan,
                        Op::Greater => FloatCC::GreaterThan,
                        Op::LessEq => FloatCC::LessThanOrEqual,
                        _ => FloatCC::GreaterThanOrEqual,
                    };
                    let cmp = b.ins().fcmp(cc, a, r);
                    let f1 = b.ins().f32const(1.0);
                    let f0 = b.ins().f32const(0.0);
                    let out = b.ins().select(cmp, f1, f0);
                    push_num(&mut b, sp - 2, out);
                }
                Op::LessOrGreater => {
                    let (a, _) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let is_lt = b.ins().fcmp(FloatCC::LessThan, a, r);
                    let is_gt = b.ins().fcmp(FloatCC::GreaterThan, a, r);
                    let fm1 = b.ins().f32const(-1.0);
                    let f0 = b.ins().f32const(0.0);
                    let f1 = b.ins().f32const(1.0);
                    let gt_or_eq = b.ins().select(is_gt, f1, f0);
                    let out = b.ins().select(is_lt, fm1, gt_or_eq);
                    push_num(&mut b, sp - 2, out);
                }
                Op::InRange => {
                    let (val, _) = read_num_or_null(&mut b, sp - 3, entry_st.stack[sp - 3]);
                    let (lo, _) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (hi, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let ge = b.ins().fcmp(FloatCC::GreaterThanOrEqual, val, lo);
                    let le = b.ins().fcmp(FloatCC::LessThanOrEqual, val, hi);
                    let ok = b.ins().band(ge, le);
                    let f1 = b.ins().f32const(1.0);
                    let f0 = b.ins().f32const(0.0);
                    let out = b.ins().select(ok, f1, f0);
                    push_num(&mut b, sp - 3, out);
                }
                Op::Neg => {
                    // `-null` is `-0.0` in DM, matching `fneg(0.0)`.
                    let (v, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let out = b.ins().fneg(v);
                    push_num(&mut b, sp - 1, out);
                }
                Op::Not => {
                    let truthy = emit_stack_truthy(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let f0 = b.ins().f32const(0.0);
                    let f1 = b.ins().f32const(1.0);
                    let out = b.ins().select(truthy, f0, f1);
                    push_num(&mut b, sp - 1, out);
                }
                Op::IsTypeDeclared(_) => {
                    let vk = entry_st.stack[sp - 1];
                    let f0 = b.ins().f32const(0.0);
                    let f1 = b.ins().f32const(1.0);
                    let out = match analyzed.declared_types[pc].unwrap() {
                        Some(ty) => {
                            let ty_idx = ty.index() as u32;
                            match vk {
                                ValKind::Obj => {
                                    let id = b.use_var(stack_obj[sp - 1]);
                                    emit_istype_obj_path(&mut b, id, ty_idx)
                                }
                                ValKind::List => {
                                    let lp = b.use_var(stack_list[sp - 1]);
                                    emit_istype_list_path(&mut b, lp, ty_idx)
                                }
                                ValKind::Null | ValKind::NumOrNull => f0,
                                ValKind::Path(_) => unreachable!(),
                            }
                        }
                        None => match vk {
                            ValKind::Null => f0,
                            ValKind::NumOrNull => {
                                let t = b.use_var(stack_tag[sp - 1]);
                                let nn = b.ins().icmp_imm_s(IntCC::NotEqual, t, 0);
                                b.ins().select(nn, f1, f0)
                            }
                            ValKind::Obj => {
                                let id = b.use_var(stack_obj[sp - 1]);
                                let nn = b
                                    .ins()
                                    .icmp_imm_s(IntCC::NotEqual, id, NULL_OBJ_ID as i64);
                                b.ins().select(nn, f1, f0)
                            }
                            ValKind::List => {
                                let lp = b.use_var(stack_list[sp - 1]);
                                let nn = b.ins().icmp_imm_s(IntCC::NotEqual, lp, 0);
                                b.ins().select(nn, f1, f0)
                            }
                            ValKind::Path(_) => unreachable!(),
                        },
                    };
                    push_num(&mut b, sp - 1, out);
                }

                Op::CallNative(nop, argc) => {
                    let base = sp - argc as usize;
                    let f0 = b.ins().f32const(0.0);
                    let f1 = b.ins().f32const(1.0);
                    match nop {
                        NativeOp::Min | NativeOp::Max => {
                            // Exact reverse-order `numeric_extremum`: preserves `Null` return
                            // and breaks `0.0` vs `Null` ties in favor of `Num(0.0)`.
                            let cc = if matches!(nop, NativeOp::Max) {
                                FloatCC::GreaterThan
                            } else {
                                FloatCC::LessThan
                            };
                            let last = base + argc as usize - 1;
                            let (mut best_v, mut best_t) =
                                read_num_or_null(&mut b, last, entry_st.stack[last]);
                            for k in (0..argc as usize - 1).rev() {
                                let (v, vt) =
                                    read_num_or_null(&mut b, base + k, entry_st.stack[base + k]);
                                let strict = b.ins().fcmp(cc, v, best_v);
                                let v_zero = b.ins().fcmp(FloatCC::Equal, v, f0);
                                let v_num = b.ins().icmp_imm_s(IntCC::NotEqual, vt, 0);
                                let best_null = b.ins().icmp_imm_s(IntCC::Equal, best_t, 0);
                                let tie_num = b.ins().band(v_zero, v_num);
                                let tie_beats = b.ins().band(tie_num, best_null);
                                let take = b.ins().bor(strict, tie_beats);
                                best_v = b.ins().select(take, v, best_v);
                                best_t = b.ins().select(take, vt, best_t);
                            }
                            push_val_tag(&mut b, base, best_v, best_t);
                        }
                        NativeOp::IsNull => {
                            let out = match entry_st.stack[base] {
                                ValKind::Null => f1,
                                ValKind::Path(_) => f0,
                                ValKind::NumOrNull => {
                                    let t = b.use_var(stack_tag[base]);
                                    let isn = b.ins().icmp_imm_s(IntCC::Equal, t, 0);
                                    b.ins().select(isn, f1, f0)
                                }
                                ValKind::Obj => {
                                    let id = b.use_var(stack_obj[base]);
                                    let isn = b
                                        .ins()
                                        .icmp_imm_s(IntCC::Equal, id, NULL_OBJ_ID as i64);
                                    b.ins().select(isn, f1, f0)
                                }
                                ValKind::List => {
                                    let lp = b.use_var(stack_list[base]);
                                    let isn = b.ins().icmp_imm_s(IntCC::Equal, lp, 0);
                                    b.ins().select(isn, f1, f0)
                                }
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::IsNum => {
                            let out = match entry_st.stack[base] {
                                ValKind::NumOrNull => {
                                    let t = b.use_var(stack_tag[base]);
                                    let is_n = b.ins().icmp_imm_s(IntCC::NotEqual, t, 0);
                                    b.ins().select(is_n, f1, f0)
                                }
                                _ => f0,
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::IsList => {
                            let out = match entry_st.stack[base] {
                                ValKind::List => {
                                    let lp = b.use_var(stack_list[base]);
                                    let is_l = b.ins().icmp_imm_s(IntCC::NotEqual, lp, 0);
                                    b.ins().select(is_l, f1, f0)
                                }
                                _ => f0,
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::IsText => {
                            push_num(&mut b, base, f0);
                        }
                        NativeOp::IsPath => {
                            let out = if argc == 1 {
                                if matches!(entry_st.stack[base], ValKind::Path(_)) {
                                    f1
                                } else {
                                    f0
                                }
                            } else {
                                match (entry_st.stack[base], entry_st.stack[base + 1]) {
                                    (ValKind::Path(p), ValKind::Path(parent)) => {
                                        if vm.is_subtype(
                                            NodeIndex::new(p as usize),
                                            NodeIndex::new(parent as usize),
                                        ) {
                                            f1
                                        } else {
                                            f0
                                        }
                                    }
                                    _ => f0,
                                }
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::IsMob
                        | NativeOp::IsObj
                        | NativeOp::IsTurf
                        | NativeOp::IsArea
                        | NativeOp::IsLoc
                        | NativeOp::IsMovable => {
                            let out = if entry_st.stack[base] == ValKind::Obj {
                                let mask: u32 = match nop {
                                    NativeOp::IsMob => 1 << (Kind::Mob as u8),
                                    NativeOp::IsObj => {
                                        (1 << (Kind::Obj as u8)) | (1 << (Kind::Movable as u8))
                                    }
                                    NativeOp::IsTurf => 1 << (Kind::Turf as u8),
                                    NativeOp::IsArea => 1 << (Kind::Area as u8),
                                    NativeOp::IsLoc => {
                                        (1 << (Kind::Atom as u8))
                                            | (1 << (Kind::Movable as u8))
                                            | (1 << (Kind::Area as u8))
                                            | (1 << (Kind::Turf as u8))
                                            | (1 << (Kind::Obj as u8))
                                            | (1 << (Kind::Mob as u8))
                                    }
                                    NativeOp::IsMovable => {
                                        (1 << (Kind::Movable as u8))
                                            | (1 << (Kind::Obj as u8))
                                            | (1 << (Kind::Mob as u8))
                                    }
                                    _ => unreachable!(),
                                };
                                let id = b.use_var(stack_obj[base]);
                                let k32 = emit_load_obj_kind(&mut b, id);
                                let valid = b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, k32, 0);
                                let bit_one = b.ins().iconst(types::I32, 1);
                                let shifted = b.ins().ishl(bit_one, k32);
                                let masked = b.ins().band_imm_s(shifted, mask as i64);
                                let hit = b.ins().icmp_imm_s(IntCC::NotEqual, masked, 0);
                                let ok = b.ins().band(valid, hit);
                                b.ins().select(ok, f1, f0)
                            } else {
                                f0
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::IsType => {
                            let vk = entry_st.stack[base];
                            let tk = entry_st.stack[base + 1];
                            let out = match (vk, tk) {
                                (ValKind::Obj, ValKind::Path(ty_idx)) => {
                                    let id = b.use_var(stack_obj[base]);
                                    emit_istype_obj_path(&mut b, id, ty_idx)
                                }
                                (ValKind::Obj, ValKind::Obj) => {
                                    let id = b.use_var(stack_obj[base]);
                                    let tid = b.use_var(stack_obj[base + 1]);
                                    let call = b.ins().call(fn_istype_obj_obj, &[ctx_ptr, id, tid]);
                                    let res = b.inst_results(call)[0];
                                    let hit = b.ins().icmp_imm_s(IntCC::NotEqual, res, 0);
                                    b.ins().select(hit, f1, f0)
                                }
                                (ValKind::List, ValKind::Path(ty_idx)) => {
                                    let lp = b.use_var(stack_list[base]);
                                    emit_istype_list_path(&mut b, lp, ty_idx)
                                }
                                _ => f0,
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::Length => {
                            let out = match entry_st.stack[base] {
                                ValKind::List => {
                                    let lp = b.use_var(stack_list[base]);
                                    let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                    let call = b.ins().call(fn_length_list, &[lp, out_addr]);
                                    let ok = b.inst_results(call)[0];
                                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                    let cont = b.create_block();
                                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                    b.switch_to_block(cont);
                                    b.ins()
                                        .load(types::F32, MemFlagsData::trusted(), out_addr, 0)
                                }
                                ValKind::Obj => {
                                    let id = b.use_var(stack_obj[base]);
                                    let call = b.ins().call(fn_length_obj_ok, &[ctx_ptr, id]);
                                    let ok = b.inst_results(call)[0];
                                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                    let cont = b.create_block();
                                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                    b.switch_to_block(cont);
                                    f0
                                }
                                _ => f0,
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::ValuesSum => {
                            let out = match entry_st.stack[base] {
                                ValKind::List => {
                                    let lp = b.use_var(stack_list[base]);
                                    let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                    let call = b.ins().call(fn_values_sum, &[lp, out_addr]);
                                    let ok = b.inst_results(call)[0];
                                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                    let cont = b.create_block();
                                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                    b.switch_to_block(cont);
                                    b.ins()
                                        .load(types::F32, MemFlagsData::trusted(), out_addr, 0)
                                }
                                _ => f0,
                            };
                            push_num(&mut b, base, out);
                        }
                        NativeOp::Clamp => {
                            // `clamp` with any Null arg can return `Value::Null`; require all 3 Num.
                            let (a0, t0) = read_num_or_null(&mut b, base, entry_st.stack[base]);
                            let (a1, t1) =
                                read_num_or_null(&mut b, base + 1, entry_st.stack[base + 1]);
                            let (a2, t2) =
                                read_num_or_null(&mut b, base + 2, entry_st.stack[base + 2]);
                            let all_t = b.ins().band(t0, t1);
                            let all_t = b.ins().band(all_t, t2);
                            require_num(&mut b, all_t, bailout_block);
                            let call = b.ins().call(fn_clamp, &[a0, a1, a2]);
                            let out = b.inst_results(call)[0];
                            push_num(&mut b, base, out);
                        }
                        _ => {
                            // Scalar math builtins: Null coerces to 0.0 (`as_num().unwrap_or(0.0)`).
                            let (a0, _) = read_num_or_null(&mut b, base, entry_st.stack[base]);
                            let out = match nop {
                                NativeOp::Abs => b.ins().fabs(a0),
                                NativeOp::Floor => b.ins().floor(a0),
                                NativeOp::Ceil => b.ins().ceil(a0),
                                NativeOp::Round if argc == 1 => b.ins().floor(a0),
                                NativeOp::Round => {
                                    // Exact match to `natives::math::round_to(x, to)`:
                                    // `((f64::from(x) / to + 0.5).floor() * to) as f32`
                                    let (step, _) = read_num_or_null(
                                        &mut b,
                                        base + 1,
                                        entry_st.stack[base + 1],
                                    );
                                    let is_zero = b.ins().fcmp(FloatCC::Equal, step, f0);
                                    let cont = b.create_block();
                                    b.ins().brif(is_zero, bailout_block, &[], cont, &[]);
                                    b.switch_to_block(cont);
                                    let x64 = b.ins().fpromote(types::F64, a0);
                                    let to64 = b.ins().fpromote(types::F64, step);
                                    let half = b.ins().f64const(0.5);
                                    let q = b.ins().fdiv(x64, to64);
                                    let shifted = b.ins().fadd(q, half);
                                    let fl = b.ins().floor(shifted);
                                    let scaled = b.ins().fmul(fl, to64);
                                    b.ins().fdemote(types::F32, scaled)
                                }
                                NativeOp::Trunc => b.ins().trunc(a0),
                                NativeOp::Fract => {
                                    let abs_x = b.ins().fabs(a0);
                                    let inf = b.ins().f32const(f32::INFINITY);
                                    let is_inf = b.ins().fcmp(FloatCC::Equal, abs_x, inf);
                                    let tr = b.ins().trunc(a0);
                                    let frac = b.ins().fsub(a0, tr);
                                    b.ins().select(is_inf, f0, frac)
                                }
                                NativeOp::Sign => {
                                    let fm1 = b.ins().f32const(-1.0);
                                    let gt = b.ins().fcmp(FloatCC::GreaterThan, a0, f0);
                                    let lt = b.ins().fcmp(FloatCC::LessThan, a0, f0);
                                    let neg_or_zero = b.ins().select(lt, fm1, f0);
                                    b.ins().select(gt, f1, neg_or_zero)
                                }
                                NativeOp::IsInf => {
                                    let abs_x = b.ins().fabs(a0);
                                    let inf = b.ins().f32const(f32::INFINITY);
                                    let is_inf = b.ins().fcmp(FloatCC::Equal, abs_x, inf);
                                    b.ins().select(is_inf, f1, f0)
                                }
                                NativeOp::IsNan => {
                                    let is_nan = b.ins().fcmp(FloatCC::Unordered, a0, a0);
                                    b.ins().select(is_nan, f1, f0)
                                }
                                NativeOp::Sqrt => {
                                    let neg = b.ins().fcmp(FloatCC::LessThan, a0, f0);
                                    let cont = b.create_block();
                                    b.ins().brif(neg, bailout_block, &[], cont, &[]);
                                    b.switch_to_block(cont);
                                    b.ins().sqrt(a0)
                                }
                                NativeOp::Sin => {
                                    let call = b.ins().call(fn_sin, &[a0]);
                                    b.inst_results(call)[0]
                                }
                                NativeOp::Cos => {
                                    let call = b.ins().call(fn_cos, &[a0]);
                                    b.inst_results(call)[0]
                                }
                                NativeOp::Tan => {
                                    let call = b.ins().call(fn_tan, &[a0]);
                                    b.inst_results(call)[0]
                                }
                                NativeOp::ArcTan if argc == 1 => {
                                    let call = b.ins().call(fn_arctan1, &[a0]);
                                    b.inst_results(call)[0]
                                }
                                NativeOp::ArcTan => {
                                    let (a1, _) = read_num_or_null(
                                        &mut b,
                                        base + 1,
                                        entry_st.stack[base + 1],
                                    );
                                    let call = b.ins().call(fn_arctan2, &[a0, a1]);
                                    b.inst_results(call)[0]
                                }
                                NativeOp::Log if argc == 1 => {
                                    let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                    let call = b.ins().call(fn_log1, &[a0, out_addr]);
                                    let ok = b.inst_results(call)[0];
                                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                    let cont = b.create_block();
                                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                    b.switch_to_block(cont);
                                    b.ins()
                                        .load(types::F32, MemFlagsData::trusted(), out_addr, 0)
                                }
                                NativeOp::Log => {
                                    let (a1, _) = read_num_or_null(
                                        &mut b,
                                        base + 1,
                                        entry_st.stack[base + 1],
                                    );
                                    let out_addr = b.ins().stack_addr(ptr_ty, out_slot, 0);
                                    let call = b.ins().call(fn_log2, &[a0, a1, out_addr]);
                                    let ok = b.inst_results(call)[0];
                                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                                    let cont = b.create_block();
                                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                                    b.switch_to_block(cont);
                                    b.ins()
                                        .load(types::F32, MemFlagsData::trusted(), out_addr, 0)
                                }
                                NativeOp::Lerp => {
                                    let (a1, _) = read_num_or_null(
                                        &mut b,
                                        base + 1,
                                        entry_st.stack[base + 1],
                                    );
                                    let (t, _) = read_num_or_null(
                                        &mut b,
                                        base + 2,
                                        entry_st.stack[base + 2],
                                    );
                                    let diff = b.ins().fsub(a1, a0);
                                    let scaled = b.ins().fmul(diff, t);
                                    let mid = b.ins().fadd(a0, scaled);
                                    let is_one = b.ins().fcmp(FloatCC::Equal, t, f1);
                                    let r1 = b.ins().select(is_one, a1, mid);
                                    let is_zero = b.ins().fcmp(FloatCC::Equal, t, f0);
                                    b.ins().select(is_zero, a0, r1)
                                }
                                _ => unreachable!(),
                            };
                            push_num(&mut b, base, out);
                        }
                    }
                }

                Op::RangeInit => {
                    let (start, t0) = read_num_or_null(&mut b, sp - 3, entry_st.stack[sp - 3]);
                    let (end, t1) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (step, t2) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let all_t = b.ins().band(t0, t1);
                    let all_t = b.ins().band(all_t, t2);
                    require_num(&mut b, all_t, bailout_block);
                    b.def_var(r_cur[rdepth], start);
                    b.def_var(r_end[rdepth], end);
                    b.def_var(r_step[rdepth], step);
                }
                Op::RangePop(_) => {}
                Op::RangeNext(exit_pc) | Op::RangeNextSlot(_, exit_pc) => {
                    let d = rdepth - 1;
                    let cur = b.use_var(r_cur[d]);
                    let end = b.use_var(r_end[d]);
                    let step = b.use_var(r_step[d]);
                    let fz = b.ins().f32const(0.0);
                    let pos_step = b.ins().fcmp(FloatCC::GreaterThan, step, fz);
                    let nz_step = b.ins().fcmp(FloatCC::NotEqual, step, fz);
                    let o8 = b.ins().iconst(types::I8, 1);
                    let not_pos = b.ins().bxor(pos_step, o8);
                    let else_step = b.ins().band(nz_step, not_pos);
                    let le_end = b.ins().fcmp(FloatCC::LessThanOrEqual, cur, end);
                    let ge_end = b.ins().fcmp(FloatCC::GreaterThanOrEqual, cur, end);
                    let ok_pos = b.ins().band(pos_step, le_end);
                    let ok_else = b.ins().band(else_step, ge_end);
                    let active = b.ins().bor(ok_pos, ok_else);
                    let body_prep = b.create_block();
                    b.ins().brif(
                        active,
                        body_prep,
                        &[],
                        pc_blocks[exit_pc as usize].unwrap(),
                        &[],
                    );
                    b.switch_to_block(body_prep);
                    let next_cur = b.ins().fadd(cur, step);
                    b.def_var(r_cur[d], next_cur);
                    if let Op::RangeNextSlot(slot, _) = op {
                        let o8 = b.ins().iconst(types::I8, 1);
                        b.def_var(slot_val[slot as usize], cur);
                        b.def_var(slot_tag[slot as usize], o8);
                    } else {
                        push_num(&mut b, sp, cur);
                    }
                    b.ins().jump(pc_blocks[next_pc].unwrap(), &[]);
                    terminated = true;
                }

                Op::IterStart(spec_idx) => {
                    let lp = read_list_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let sp_val = b.ins().iconst(types::I32, spec_idx as i64);
                    let d_val = b.ins().iconst(types::I32, idepth as i64);
                    let call = b
                        .ins()
                        .call(fn_iter_start, &[ctx_ptr, lp, sp_val, d_val]);
                    let ok = b.inst_results(call)[0];
                    let cont = b.create_block();
                    let ok_flag = b.ins().icmp_imm_s(IntCC::NotEqual, ok, 0);
                    b.ins().brif(ok_flag, cont, &[], bailout_block, &[]);
                    b.switch_to_block(cont);
                    let ptr_val = b.ins().load(
                        ptr_ty,
                        MemFlagsData::trusted(),
                        ctx_ptr,
                        off_iter_ptrs + (idepth as i32) * ptr_bytes,
                    );
                    let len_val = b.ins().load(
                        types::I64,
                        MemFlagsData::trusted(),
                        ctx_ptr,
                        off_iter_lens + (idepth as i32) * 8,
                    );
                    let z64 = b.ins().iconst(types::I64, 0);
                    b.def_var(it_ptr[idepth], ptr_val);
                    b.def_var(it_len[idepth], len_val);
                    b.def_var(it_idx[idepth], z64);
                }
                Op::IterPop(_) => {}
                Op::IterNextSlot(slot, exit_pc) => {
                    let d = idepth - 1;
                    let idx = b.use_var(it_idx[d]);
                    let len = b.use_var(it_len[d]);
                    let has_more = b.ins().icmp(IntCC::UnsignedLessThan, idx, len);
                    let body_prep = b.create_block();
                    b.ins().brif(
                        has_more,
                        body_prep,
                        &[],
                        pc_blocks[exit_pc as usize].unwrap(),
                        &[],
                    );
                    b.switch_to_block(body_prep);
                    let base_ptr = b.use_var(it_ptr[d]);
                    let byte_off = b.ins().ishl_imm_u(idx, 2);
                    let elem_ptr = b.ins().iadd(base_ptr, byte_off);
                    let obj_id = b
                        .ins()
                        .load(types::I32, MemFlagsData::trusted(), elem_ptr, 0);
                    let next_idx = b.ins().iadd_imm_s(idx, 1);
                    b.def_var(it_idx[d], next_idx);
                    b.def_var(slot_obj[slot as usize], obj_id);
                    b.ins().jump(pc_blocks[next_pc].unwrap(), &[]);
                    terminated = true;
                }

                Op::SwitchPush => {
                    let k = entry_st.stack[sp - 1];
                    match k {
                        ValKind::NumOrNull | ValKind::Null => {
                            let (v, t) = read_num_or_null(&mut b, sp - 1, k);
                            b.def_var(sw_val[swdepth], v);
                            b.def_var(sw_tag[swdepth], t);
                        }
                        ValKind::Obj => {
                            let id = b.use_var(stack_obj[sp - 1]);
                            b.def_var(sw_obj[swdepth], id);
                        }
                        _ => unreachable!(),
                    }
                }
                Op::SwitchPop => {}
                Op::SwitchMatchExact(target) => {
                    let d = swdepth - 1;
                    let sw_k = entry_st.switch_stack[d];
                    let case_k = entry_st.stack[sp - 1];
                    let eq = match sw_k {
                        ValKind::NumOrNull => {
                            let sv = b.use_var(sw_val[d]);
                            let st = b.use_var(sw_tag[d]);
                            let (cv, ct) = read_num_or_null(&mut b, sp - 1, case_k);
                            emit_dm_eq_num(&mut b, sv, st, cv, ct)
                        }
                        ValKind::Obj => {
                            let sid = b.use_var(sw_obj[d]);
                            let cid = read_obj_or_null(&mut b, sp - 1, case_k);
                            b.ins().icmp(IntCC::Equal, sid, cid)
                        }
                        _ => unreachable!(),
                    };
                    let target_blk = pc_blocks[target as usize].unwrap();
                    let next_blk = pc_blocks[next_pc].unwrap();
                    b.ins().brif(eq, target_blk, &[], next_blk, &[]);
                    terminated = true;
                }
                Op::SwitchMatchRange(target) => {
                    let d = swdepth - 1;
                    let sv = b.use_var(sw_val[d]);
                    let st = b.use_var(sw_tag[d]);
                    let (lo_v, _) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (hi_v, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    // Exact match to `vm_exec.rs`: input MUST be `Value::Num` (never Null),
                    // while `lo`/`hi` coerce Null to 0.0 via `.as_num()`.
                    let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, st, 0);
                    let ge = b.ins().fcmp(FloatCC::GreaterThanOrEqual, sv, lo_v);
                    let le = b.ins().fcmp(FloatCC::LessThanOrEqual, sv, hi_v);
                    let in_bounds = b.ins().band(ge, le);
                    let ok = b.ins().band(is_num, in_bounds);
                    let target_blk = pc_blocks[target as usize].unwrap();
                    let next_blk = pc_blocks[next_pc].unwrap();
                    b.ins().brif(ok, target_blk, &[], next_blk, &[]);
                    terminated = true;
                }
                Op::SwitchTable(idx) => {
                    let d = swdepth - 1;
                    let sv = b.use_var(sw_val[d]);
                    let st = b.use_var(sw_tag[d]);
                    let tab = &cp.switch_tables[idx as usize];
                    let default_blk = pc_blocks[tab.default_target as usize].unwrap();
                    let null_blk = tab
                        .null_target
                        .map_or(default_blk, |t| pc_blocks[t as usize].unwrap());
                    let is_null = b.ins().icmp_imm_s(IntCC::Equal, st, 0);
                    let num_blk = b.create_block();
                    b.ins().brif(is_null, null_blk, &[], num_blk, &[]);

                    b.switch_to_block(num_blk);
                    let fz = b.ins().f32const(0.0);
                    let is_zero = b.ins().fcmp(FloatCC::Equal, sv, fz);
                    let norm = b.ins().select(is_zero, fz, sv);
                    let bits_val = b.ins().bitcast(types::I32, MemFlagsData::new(), norm);
                    let mut entries: Vec<(u32, u32)> =
                        tab.nums.iter().map(|(&k, &t)| (k, t)).collect();
                    entries.sort_unstable_by_key(|&(k, _)| k);
                    emit_switch_bsearch(&mut b, bits_val, &entries, &pc_blocks, default_blk);
                    terminated = true;
                }

                Op::Jump(target) => {
                    let t = target as usize;
                    if t <= pc {
                        let cur_b = b.use_var(budget_var);
                        let cur_be = b.use_var(backedge_var);
                        let next_be = b.ins().iadd_imm_s(cur_be, 1);
                        b.def_var(backedge_var, next_be);
                        let max_b = b.use_var(max_budget_var);
                        let ex_b = b.ins().icmp(IntCC::UnsignedGreaterThan, cur_b, max_b);
                        let ex_be = b.ins().icmp(IntCC::UnsignedGreaterThan, next_be, max_b);
                        let exceeded = b.ins().bor(ex_b, ex_be);
                        b.ins()
                            .brif(exceeded, bailout_block, &[], pc_blocks[t].unwrap(), &[]);
                    } else {
                        b.ins().jump(pc_blocks[t].unwrap(), &[]);
                    }
                    terminated = true;
                }
                Op::JumpIfFalse(target) | Op::NotJumpIfFalse(target) => {
                    let truthy = emit_stack_truthy(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let target_blk = pc_blocks[target as usize].unwrap();
                    let next_blk = pc_blocks[next_pc].unwrap();
                    if matches!(op, Op::JumpIfFalse(_)) {
                        b.ins().brif(truthy, next_blk, &[], target_blk, &[]);
                    } else {
                        b.ins().brif(truthy, target_blk, &[], next_blk, &[]);
                    }
                    terminated = true;
                }
                Op::SlotJumpIfFalse(slot, target) => {
                    let s = slot as usize;
                    let truthy = match analyzed.slot_kinds[s] {
                        SLOT_KIND_NUM => {
                            let v = b.use_var(slot_val[s]);
                            let t = b.use_var(slot_tag[s]);
                            emit_truthy_num(&mut b, v, t)
                        }
                        SLOT_KIND_OBJ => {
                            let id = b.use_var(slot_obj[s]);
                            b.ins()
                                .icmp_imm_s(IntCC::NotEqual, id, NULL_OBJ_ID as i64)
                        }
                        SLOT_KIND_LIST => {
                            let lp = b.use_var(slot_list[s]);
                            b.ins().icmp_imm_s(IntCC::NotEqual, lp, 0)
                        }
                        _ => unreachable!(),
                    };
                    let target_blk = pc_blocks[target as usize].unwrap();
                    let next_blk = pc_blocks[next_pc].unwrap();
                    b.ins().brif(truthy, next_blk, &[], target_blk, &[]);
                    terminated = true;
                }
                Op::JumpIfFalseKeep(target) => {
                    let top = entry_st.stack[sp - 1];
                    let target_blk = pc_blocks[target as usize].unwrap();
                    match top {
                        ValKind::Null => {
                            emit_write_null_all(&mut b, sp - 1);
                            b.ins().jump(target_blk, &[]);
                        }
                        ValKind::Path(_) => {
                            b.ins().jump(pc_blocks[next_pc].unwrap(), &[]);
                        }
                        ValKind::NumOrNull => {
                            let v = b.use_var(stack_val[sp - 1]);
                            let t = b.use_var(stack_tag[sp - 1]);
                            let truthy = emit_truthy_num(&mut b, v, t);
                            b.ins().brif(
                                truthy,
                                pc_blocks[next_pc].unwrap(),
                                &[],
                                target_blk,
                                &[],
                            );
                        }
                        ValKind::Obj | ValKind::List => {
                            // Falsy taken edge is provably `Value::Null`: materialize all null
                            // sentinels in a trampoline block so CFG joins to NumOrNull/Obj/List
                            // always observe exact Null!
                            let truthy = emit_stack_truthy(&mut b, sp - 1, top);
                            let falsy_blk = b.create_block();
                            b.ins().brif(
                                truthy,
                                pc_blocks[next_pc].unwrap(),
                                &[],
                                falsy_blk,
                                &[],
                            );
                            b.switch_to_block(falsy_blk);
                            emit_write_null_all(&mut b, sp - 1);
                            b.ins().jump(target_blk, &[]);
                        }
                    }
                    terminated = true;
                }
                Op::JumpIfTrueKeep(target) => {
                    let top = entry_st.stack[sp - 1];
                    match top {
                        ValKind::Null => {
                            b.ins().jump(pc_blocks[next_pc].unwrap(), &[]);
                        }
                        ValKind::Path(_) => {
                            b.ins().jump(pc_blocks[target as usize].unwrap(), &[]);
                        }
                        ValKind::NumOrNull | ValKind::Obj | ValKind::List => {
                            let truthy = emit_stack_truthy(&mut b, sp - 1, top);
                            b.ins().brif(
                                truthy,
                                pc_blocks[target as usize].unwrap(),
                                &[],
                                pc_blocks[next_pc].unwrap(),
                                &[],
                            );
                        }
                    }
                    terminated = true;
                }
                Op::JumpIfNullKeep(target) => {
                    let top = entry_st.stack[sp - 1];
                    let target_blk = pc_blocks[target as usize].unwrap();
                    match top {
                        ValKind::Null => {
                            emit_write_null_all(&mut b, sp - 1);
                            b.ins().jump(target_blk, &[]);
                        }
                        ValKind::Path(_) => {
                            b.ins().jump(pc_blocks[next_pc].unwrap(), &[]);
                        }
                        ValKind::NumOrNull | ValKind::Obj | ValKind::List => {
                            let is_null = match top {
                                ValKind::NumOrNull => {
                                    let t = b.use_var(stack_tag[sp - 1]);
                                    b.ins().icmp_imm_s(IntCC::Equal, t, 0)
                                }
                                ValKind::Obj => {
                                    let id = b.use_var(stack_obj[sp - 1]);
                                    b.ins()
                                        .icmp_imm_s(IntCC::Equal, id, NULL_OBJ_ID as i64)
                                }
                                ValKind::List => {
                                    let lp = b.use_var(stack_list[sp - 1]);
                                    b.ins().icmp_imm_s(IntCC::Equal, lp, 0)
                                }
                                _ => unreachable!(),
                            };
                            let null_blk = b.create_block();
                            b.ins().brif(
                                is_null,
                                null_blk,
                                &[],
                                pc_blocks[next_pc].unwrap(),
                                &[],
                            );
                            b.switch_to_block(null_blk);
                            emit_write_null_all(&mut b, sp - 1);
                            b.ins().jump(target_blk, &[]);
                        }
                    }
                    terminated = true;
                }
                Op::JumpIfEq(target) | Op::JumpIfNotEq(target) => {
                    let lk = entry_st.stack[sp - 2];
                    let rk = entry_st.stack[sp - 1];
                    let eq = emit_dm_eq_values(&mut b, sp - 2, lk, sp - 1, rk);
                    let target_blk = pc_blocks[target as usize].unwrap();
                    let next_blk = pc_blocks[next_pc].unwrap();
                    if matches!(op, Op::JumpIfEq(_)) {
                        b.ins().brif(eq, target_blk, &[], next_blk, &[]);
                    } else {
                        b.ins().brif(eq, next_blk, &[], target_blk, &[]);
                    }
                    terminated = true;
                }
                Op::JumpIfNotLess(target)
                | Op::JumpIfNotLessEq(target)
                | Op::JumpIfNotGreater(target)
                | Op::JumpIfNotGreaterEq(target) => {
                    let (a, _) = read_num_or_null(&mut b, sp - 2, entry_st.stack[sp - 2]);
                    let (r, _) = read_num_or_null(&mut b, sp - 1, entry_st.stack[sp - 1]);
                    let cc = match op {
                        Op::JumpIfNotLess(_) => FloatCC::LessThan,
                        Op::JumpIfNotLessEq(_) => FloatCC::LessThanOrEqual,
                        Op::JumpIfNotGreater(_) => FloatCC::GreaterThan,
                        _ => FloatCC::GreaterThanOrEqual,
                    };
                    let ok = b.ins().fcmp(cc, a, r);
                    let target_blk = pc_blocks[target as usize].unwrap();
                    let next_blk = pc_blocks[next_pc].unwrap();
                    b.ins().brif(ok, next_blk, &[], target_blk, &[]);
                    terminated = true;
                }

                Op::Ret => {
                    let used = b.use_var(budget_var);
                    b.ins()
                        .store(MemFlagsData::trusted(), used, ctx_ptr, off_budget_used);
                    match entry_st.stack[sp - 1] {
                        ValKind::Null => {
                            let ok_null = b.ins().iconst(types::I32, JIT_OK_NULL as i64);
                            b.ins().return_(&[ok_null]);
                        }
                        ValKind::NumOrNull => {
                            let v = b.use_var(stack_val[sp - 1]);
                            let t = b.use_var(stack_tag[sp - 1]);
                            b.ins()
                                .store(MemFlagsData::trusted(), v, ctx_ptr, off_out_num);
                            let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, t, 0);
                            let ok_num = b.ins().iconst(types::I32, JIT_OK_NUM as i64);
                            let ok_null = b.ins().iconst(types::I32, JIT_OK_NULL as i64);
                            let code = b.ins().select(is_num, ok_num, ok_null);
                            b.ins().return_(&[code]);
                        }
                        ValKind::Obj => {
                            let id = b.use_var(stack_obj[sp - 1]);
                            b.ins()
                                .store(MemFlagsData::trusted(), id, ctx_ptr, off_out_obj);
                            let is_null = b
                                .ins()
                                .icmp_imm_s(IntCC::Equal, id, NULL_OBJ_ID as i64);
                            let ok_null = b.ins().iconst(types::I32, JIT_OK_NULL as i64);
                            let ok_obj = b.ins().iconst(types::I32, JIT_OK_OBJ as i64);
                            let code = b.ins().select(is_null, ok_null, ok_obj);
                            b.ins().return_(&[code]);
                        }
                        _ => unreachable!(),
                    }
                    terminated = true;
                }
                Op::RetVoid => {
                    let v = b.use_var(dot_val);
                    let t = b.use_var(dot_tag);
                    let used = b.use_var(budget_var);
                    b.ins()
                        .store(MemFlagsData::trusted(), used, ctx_ptr, off_budget_used);
                    b.ins()
                        .store(MemFlagsData::trusted(), v, ctx_ptr, off_out_num);
                    let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, t, 0);
                    let ok_num = b.ins().iconst(types::I32, JIT_OK_NUM as i64);
                    let ok_null = b.ins().iconst(types::I32, JIT_OK_NULL as i64);
                    let code = b.ins().select(is_num, ok_num, ok_null);
                    b.ins().return_(&[code]);
                    terminated = true;
                }

                _ => unreachable!("unexpected op in JIT emitter: {op:?}"),
            }
        }

        if !terminated {
            let v = b.use_var(dot_val);
            let t = b.use_var(dot_tag);
            let used = b.use_var(budget_var);
            b.ins()
                .store(MemFlagsData::trusted(), used, ctx_ptr, off_budget_used);
            b.ins()
                .store(MemFlagsData::trusted(), v, ctx_ptr, off_out_num);
            let is_num = b.ins().icmp_imm_s(IntCC::NotEqual, t, 0);
            let ok_num = b.ins().iconst(types::I32, JIT_OK_NUM as i64);
            let ok_null = b.ins().iconst(types::I32, JIT_OK_NULL as i64);
            let code = b.ins().select(is_num, ok_num, ok_null);
            b.ins().return_(&[code]);
        }

        b.seal_all_blocks();
        b.finalize(engine.module.target_config());
    }

    if engine.module.define_function(func_id, &mut ctx).is_err() {
        engine.module.clear_context(&mut ctx);
        return None;
    }
    engine.module.clear_context(&mut ctx);
    if engine.module.finalize_definitions().is_err() {
        return None;
    }
    let code_ptr = engine.module.get_finalized_function(func_id);
    // SAFETY: Signature matches `unsafe extern "C" fn(*mut JitCtx) -> i32`.
    let entry: JitEntryFn = unsafe { std::mem::transmute(code_ptr) };

    let mono_caches =
        vec![JitFieldICCache::empty(); analyzed.total_mono_caches].into_boxed_slice();
    let has_num_params = analyzed.param_kinds[..cp.fixed_params].contains(&SLOT_KIND_NUM);
    let has_obj_params = analyzed.param_kinds[..cp.fixed_params].contains(&SLOT_KIND_OBJ);
    let has_list_params = analyzed.param_kinds[..cp.fixed_params].contains(&SLOT_KIND_LIST);
    Some(Box::new(JitCompiled {
        entry,
        param_kinds: analyzed.param_kinds,
        fixed_params: cp.fixed_params,
        needs_src_obj: analyzed.needs_src_obj,
        has_num_params,
        has_obj_params,
        has_list_params,
        has_iters: analyzed.max_iters > 0,
        mono_caches: UnsafeCell::new(mono_caches),
        pinned_layouts: RefCell::new(Vec::new()),
        pinned_defaults: RefCell::new(Vec::new()),
    }))
}

#[inline]
fn record_jit_bailout(vm: &mut Vm, cp: &CProc) {
    vm.vm_stats.jit_bailouts += 1;
    let next = cp.jit_bailouts.get().saturating_add(1);
    cp.jit_bailouts.set(next);
    if next >= MAX_CONSECUTIVE_JIT_BAILOUTS {
        cp.jit_state.set(JIT_STATE_REJECTED);
    }
}

#[inline]
fn resolve_or_compile_jit(
    vm: &mut Vm,
    cp: &CProc,
    next_call_delta: u32,
) -> Option<*const JitCompiled> {
    let state = cp.jit_state.get();
    if state == JIT_STATE_READY {
        return Some(cp.jit_code_ptr.get() as *const JitCompiled);
    }
    if state == JIT_STATE_REJECTED {
        return None;
    }
    let thresh = jit_threshold();
    if cp.call_count.get().saturating_add(next_call_delta) < thresh
        && cp.heat.get().saturating_add(next_call_delta) < thresh
    {
        return None;
    }
    let ptr_opt = JIT_ENGINE.with(|cell| {
        let mut guard = cell.borrow_mut();
        let engine_opt = guard.get_or_insert_with(JitEngine::new);
        let engine = engine_opt.as_mut()?;
        let compiled = compile_to_native(engine, vm, cp)?;
        let raw = (&*compiled) as *const JitCompiled;
        engine.compiled.push(compiled);
        Some(raw)
    });
    match ptr_opt {
        Some(raw) => {
            cp.jit_code_ptr.set(raw as usize);
            cp.jit_state.set(JIT_STATE_READY);
            vm.vm_stats.jit_compiled += 1;
            Some(raw)
        }
        None => {
            cp.jit_state.set(JIT_STATE_REJECTED);
            None
        }
    }
}

#[inline]
fn unbox_src_obj(vm: &Vm, src: &Value) -> Option<u32> {
    match src {
        Value::Ref(id) => {
            if id.0 == NULL_OBJ_ID {
                return None;
            }
            Some(if vm.obj(*id).is_some() {
                id.0
            } else {
                NULL_OBJ_ID
            })
        }
        Value::Null => Some(NULL_OBJ_ID),
        _ => None,
    }
}

/// Unbox one parameter into the `MaybeUninit` argument arrays.
/// SAFETY: `i < MAX_JIT_PARAMS` and the caller passes the buffer matching `kind`.
#[inline]
unsafe fn unbox_param(
    vm: &Vm,
    kind: u8,
    i: usize,
    slot_val: &Value,
    num_args: *mut f32,
    num_arg_tags: *mut u8,
    obj_args: *mut u32,
    list_args: *mut *const ListCell,
) -> bool {
    match kind {
        SLOT_KIND_UNUSED => true,
        SLOT_KIND_NUM => match slot_val {
            Value::Num(n) => {
                num_args.add(i).write(*n);
                num_arg_tags.add(i).write(1);
                true
            }
            Value::Null => {
                num_args.add(i).write(0.0);
                num_arg_tags.add(i).write(0);
                true
            }
            _ => false,
        },
        SLOT_KIND_OBJ => match slot_val {
            Value::Ref(id) => {
                if id.0 == NULL_OBJ_ID {
                    return false;
                }
                let live_id = if vm.obj(*id).is_some() {
                    id.0
                } else {
                    NULL_OBJ_ID
                };
                obj_args.add(i).write(live_id);
                true
            }
            Value::Null => {
                obj_args.add(i).write(NULL_OBJ_ID);
                true
            }
            _ => false,
        },
        SLOT_KIND_LIST => match slot_val {
            Value::List(rc) => {
                let Some(ptr) = live_list_ptr(vm, rc) else {
                    return false;
                };
                list_args.add(i).write(ptr);
                true
            }
            Value::Null => {
                list_args.add(i).write(std::ptr::null());
                true
            }
            _ => false,
        },
        _ => false,
    }
}

/// Frameless Cranelift JIT entry called directly from `invoke_proc_entry_pos`
/// before allocating a `Frame`, `slot_locals`, `call_stack` entry, or `LiveFrameGuard`.
#[inline]
pub(super) fn try_exec_jit_frameless(
    vm: &mut Vm,
    cp: &CProc,
    src: &Value,
    usr: &Value,
    pos: &[Value],
) -> Option<Value> {
    if !jit_enabled() || cp.param_has_code {
        return None;
    }
    let compiled_ptr = resolve_or_compile_jit(vm, cp, 1)?;
    // SAFETY: `compiled_ptr` lives in this thread's `JIT_ENGINE` for the thread lifetime,
    // and `Rc<CProc>` is `!Send`.
    let compiled = unsafe { &*compiled_ptr };

    // Use `MaybeUninit` so unused parameter slots are never zero-initialized on entry;
    // JIT IR only reads indices `i` with matching `compiled.param_kinds[i]`.
    let mut num_args = MaybeUninit::<[f32; MAX_JIT_PARAMS]>::uninit();
    let mut num_arg_tags = MaybeUninit::<[u8; MAX_JIT_PARAMS]>::uninit();
    let mut obj_args = MaybeUninit::<[u32; MAX_JIT_PARAMS]>::uninit();
    let mut list_args = MaybeUninit::<[*const ListCell; MAX_JIT_PARAMS]>::uninit();
    let num_ptr = num_args.as_mut_ptr().cast::<f32>();
    let tag_ptr = num_arg_tags.as_mut_ptr().cast::<u8>();
    let obj_ptr = obj_args.as_mut_ptr().cast::<u32>();
    let list_ptr = list_args.as_mut_ptr().cast::<*const ListCell>();

    for i in 0..compiled.fixed_params {
        let kind = compiled.param_kinds[i];
        if kind == SLOT_KIND_UNUSED {
            continue;
        }
        let raw = pos.get(i).unwrap_or(&Value::Null);
        let slot_val = match (raw, cp.param_defaults.get(i).and_then(|d| d.as_ref())) {
            (Value::Null, Some(ParamDefault::Literal(v))) => v,
            (Value::Null, Some(ParamDefault::Code(_))) => return None,
            (v, _) => v,
        };
        let ok = unsafe {
            unbox_param(
                vm, kind, i, slot_val, num_ptr, tag_ptr, obj_ptr, list_ptr,
            )
        };
        if !ok {
            record_jit_bailout(vm, cp);
            return None;
        }
    }

    let src_obj = if compiled.needs_src_obj {
        match unbox_src_obj(vm, src) {
            Some(id) => id,
            None => {
                record_jit_bailout(vm, cp);
                return None;
            }
        }
    } else {
        NULL_OBJ_ID
    };

    let max_budget = 2_000_000_000u64.saturating_sub(vm.budget);
    if max_budget == 0 {
        return None;
    }

    let mono_caches_ptr = unsafe {
        let slice = &mut *compiled.mono_caches.get();
        if slice.is_empty() {
            std::ptr::null_mut()
        } else {
            slice.as_mut_ptr()
        }
    };
    let mut jit_ctx = JitCtx {
        vm: vm as *mut Vm,
        cp: cp as *const CProc,
        obj_pages_ptr: vm.objs.pages_as_ptr(),
        obj_pages_len: vm.objs.pages_len(),
        mono_caches_ptr,
        compiled: compiled_ptr,
        num_args: if compiled.has_num_params {
            num_ptr
        } else {
            std::ptr::null()
        },
        num_arg_tags: if compiled.has_num_params {
            tag_ptr
        } else {
            std::ptr::null()
        },
        obj_args: if compiled.has_obj_params {
            obj_ptr
        } else {
            std::ptr::null()
        },
        list_args: if compiled.has_list_params {
            list_ptr
        } else {
            std::ptr::null()
        },
        iter_ptrs: MaybeUninit::uninit(),
        iter_lens: MaybeUninit::uninit(),
        max_budget,
        budget_used: 0,
        src_obj,
        out_num: 0.0,
        out_obj: NULL_OBJ_ID,
        iter_storage: compiled.has_iters.then(|| JIT_ITERS.take()),
    };

    // SAFETY: `jit_ctx` pointers remain valid for the duration of this non-reentrant call.
    let status = unsafe { (compiled.entry)(&mut jit_ctx) };
    if let Some(storage) = jit_ctx.iter_storage {
        JIT_ITERS.set(storage);
    }
    match status {
        JIT_OK_NUM | JIT_OK_NULL | JIT_OK_OBJ => {
            let _ = Frame::next_id();
            cp.call_count.set(cp.call_count.get().saturating_add(1));
            cp.jit_bailouts.set(0);
            vm.budget = vm.budget.saturating_add(jit_ctx.budget_used);
            vm.vm_stats.vm_calls += 1;
            vm.vm_stats.jit_calls += 1;
            if let Value::Ref(id) = src {
                if vm.gc_counts.as_ref().is_some_and(|c| c.count(*id) == 0) {
                    vm.gc_queue_candidate(*id);
                }
            }
            if let Value::Ref(id) = usr {
                if vm.gc_counts.as_ref().is_some_and(|c| c.count(*id) == 0) {
                    vm.gc_queue_candidate(*id);
                }
            }
            Some(match status {
                JIT_OK_NUM => Value::Num(jit_ctx.out_num),
                JIT_OK_OBJ => {
                    let id = ObjId(jit_ctx.out_obj);
                    if vm.gc_counts.as_ref().is_some_and(|c| c.count(id) == 0) {
                        vm.gc_queue_candidate(id);
                    }
                    Value::Ref(id)
                }
                _ => Value::Null,
            })
        }
        _ => {
            record_jit_bailout(vm, cp);
            None
        }
    }
}

/// Attempt to compile (once hot) and execute `cp` via Cranelift native code.
/// Returns `true` if JIT completed execution and wrote `f.dot`; returns `false`
/// if `cp` is cold, ineligible, or bailed out (zero VM state modified).
pub(super) fn try_exec_jit(vm: &mut Vm, f: &mut Frame, cp: &CProc) -> bool {
    if !jit_enabled()
        || vm.has_gc_pending()
        || f.dead_catch().is_some()
        || f.args_used.get()
        || f.has_locals()
        || f.has_statics()
    {
        return false;
    }

    let Some(compiled_ptr) = resolve_or_compile_jit(vm, cp, 0) else {
        return false;
    };

    // SAFETY: `compiled_ptr` lives in this thread's `JIT_ENGINE` for the thread lifetime,
    // and `Rc<CProc>` is `!Send`.
    let compiled = unsafe { &*compiled_ptr };

    let mut num_args = MaybeUninit::<[f32; MAX_JIT_PARAMS]>::uninit();
    let mut num_arg_tags = MaybeUninit::<[u8; MAX_JIT_PARAMS]>::uninit();
    let mut obj_args = MaybeUninit::<[u32; MAX_JIT_PARAMS]>::uninit();
    let mut list_args = MaybeUninit::<[*const ListCell; MAX_JIT_PARAMS]>::uninit();
    let num_ptr = num_args.as_mut_ptr().cast::<f32>();
    let tag_ptr = num_arg_tags.as_mut_ptr().cast::<u8>();
    let obj_ptr = obj_args.as_mut_ptr().cast::<u32>();
    let list_ptr = list_args.as_mut_ptr().cast::<*const ListCell>();

    for i in 0..compiled.fixed_params {
        let kind = compiled.param_kinds[i];
        if kind == SLOT_KIND_UNUSED {
            continue;
        }
        let Some(slot_val) = f.slot_locals.get(i) else {
            return false;
        };
        let ok = unsafe {
            unbox_param(
                vm, kind, i, slot_val, num_ptr, tag_ptr, obj_ptr, list_ptr,
            )
        };
        if !ok {
            record_jit_bailout(vm, cp);
            return false;
        }
    }

    let src_obj = if compiled.needs_src_obj {
        match unbox_src_obj(vm, &f.src) {
            Some(id) => id,
            None => {
                record_jit_bailout(vm, cp);
                return false;
            }
        }
    } else {
        NULL_OBJ_ID
    };

    let max_budget = 2_000_000_000u64.saturating_sub(vm.budget);
    if max_budget == 0 {
        return false;
    }

    let mono_caches_ptr = unsafe {
        let slice = &mut *compiled.mono_caches.get();
        if slice.is_empty() {
            std::ptr::null_mut()
        } else {
            slice.as_mut_ptr()
        }
    };
    let mut jit_ctx = JitCtx {
        vm: vm as *mut Vm,
        cp: cp as *const CProc,
        obj_pages_ptr: vm.objs.pages_as_ptr(),
        obj_pages_len: vm.objs.pages_len(),
        mono_caches_ptr,
        compiled: compiled_ptr,
        num_args: if compiled.has_num_params {
            num_ptr
        } else {
            std::ptr::null()
        },
        num_arg_tags: if compiled.has_num_params {
            tag_ptr
        } else {
            std::ptr::null()
        },
        obj_args: if compiled.has_obj_params {
            obj_ptr
        } else {
            std::ptr::null()
        },
        list_args: if compiled.has_list_params {
            list_ptr
        } else {
            std::ptr::null()
        },
        iter_ptrs: MaybeUninit::uninit(),
        iter_lens: MaybeUninit::uninit(),
        max_budget,
        budget_used: 0,
        src_obj,
        out_num: 0.0,
        out_obj: NULL_OBJ_ID,
        iter_storage: compiled.has_iters.then(|| JIT_ITERS.take()),
    };

    // SAFETY: `jit_ctx` pointers remain valid for the duration of this non-reentrant call.
    let status = unsafe { (compiled.entry)(&mut jit_ctx) };
    if let Some(storage) = jit_ctx.iter_storage {
        JIT_ITERS.set(storage);
    }
    match status {
        JIT_OK_NUM => {
            cp.jit_bailouts.set(0);
            vm.budget = vm.budget.saturating_add(jit_ctx.budget_used);
            vm.vm_stats.vm_calls += 1;
            vm.vm_stats.jit_calls += 1;
            let old = std::mem::replace(&mut f.dot, Value::Num(jit_ctx.out_num));
            if old.is_gc() {
                vm.gc_release(&old);
            }
            true
        }
        JIT_OK_NULL => {
            cp.jit_bailouts.set(0);
            vm.budget = vm.budget.saturating_add(jit_ctx.budget_used);
            vm.vm_stats.vm_calls += 1;
            vm.vm_stats.jit_calls += 1;
            let old = std::mem::replace(&mut f.dot, Value::Null);
            if old.is_gc() {
                vm.gc_release(&old);
            }
            true
        }
        JIT_OK_OBJ => {
            cp.jit_bailouts.set(0);
            vm.budget = vm.budget.saturating_add(jit_ctx.budget_used);
            vm.vm_stats.vm_calls += 1;
            vm.vm_stats.jit_calls += 1;
            let new_val = Value::Ref(ObjId(jit_ctx.out_obj));
            vm.gc_retain(&new_val);
            let old = std::mem::replace(&mut f.dot, new_val);
            if old.is_gc() {
                vm.gc_release(&old);
            }
            true
        }
        _ => {
            record_jit_bailout(vm, cp);
            false
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn run_mode(src: &str, use_vm: bool, jit: bool, threshold: u32, verify_gc: bool) -> (Vm, String) {
        let exec = || {
            let dir = tempfile::tempdir().unwrap();
            let dme = dir.path().join("jit_test.dme");
            std::fs::write(&dme, src).unwrap();
            let (ctx, tree, _) = crate::load(&dme, false, None).unwrap();
            let mut vm = Vm::new(ctx, tree, dir.path().into(), Default::default());
            vm.vm_enabled = use_vm;
            if verify_gc {
                vm.gc_verify_override = Some((1, true));
            }
            vm.boot(&[]).unwrap();
            let sym = vm.intern("OUT");
            let val = vm.get_global_sym(sym).unwrap().unwrap_or(Value::Null);
            let out = vm.flat(&val).to_string();
            (vm, out)
        };
        with_jit_override(jit, threshold, exec)
    }

    fn assert_three_tier_parity(
        src: &str,
        global_procs: &[&'static str],
        type_procs: &[(&str, &'static str)],
        expect_max_bailouts: Option<u64>,
    ) -> (Vm, String) {
        let (_, ast_out) = run_mode(src, false, false, 64, false);
        let (_, bc_out) = run_mode(src, true, false, 64, true);
        assert_eq!(bc_out, ast_out, "Bytecode vs AST mismatch");

        let (mut jit_vm, jit_out) = run_mode(src, true, true, 1, true);
        assert_eq!(jit_out, bc_out, "JIT vs Bytecode mismatch");
        assert_eq!(jit_out, ast_out, "JIT vs AST mismatch");

        let root = jit_vm.tree.root().index();
        for &name in global_procs {
            let cp = jit_vm
                .get_or_compile_proc(root, 0, name)
                .unwrap_or_else(|| panic!("global proc /{name} must compile"));
            assert_eq!(
                cp.jit_state.get(),
                JIT_STATE_READY,
                "global proc /{name} must compile to JIT_STATE_READY (state={})",
                cp.jit_state.get()
            );
        }
        for &(ty_path, name) in type_procs {
            let ty = jit_vm
                .find_type(ty_path)
                .unwrap_or_else(|| panic!("type {ty_path} must exist"));
            let cp = jit_vm
                .get_or_compile_proc(ty, 0, name)
                .unwrap_or_else(|| panic!("type proc {ty_path}/proc/{name} must compile"));
            assert_eq!(
                cp.jit_state.get(),
                JIT_STATE_READY,
                "type proc {ty_path}/proc/{name} must compile to JIT_STATE_READY (state={})",
                cp.jit_state.get()
            );
        }
        assert!(
            jit_vm.vm_stats.jit_calls > 0,
            "expected jit_calls > 0, got {}",
            jit_vm.vm_stats.jit_calls
        );
        if let Some(max_b) = expect_max_bailouts {
            assert!(
                jit_vm.vm_stats.jit_bailouts <= max_b,
                "expected jit_bailouts <= {max_b}, got {}",
                jit_vm.vm_stats.jit_bailouts
            );
        }
        (jit_vm, jit_out)
    }

    #[test]
    fn d1_load_instance_var_ic_and_nullable_num_params() {
        assert!(
            value_num_null_jit_layout().is_some(),
            "value_num_null_jit_layout() must discover exact tag/payload offsets"
        );

        // Happy-path polymorphic LoadInstanceVar + nullable num params -> ZERO bailouts!
        let happy_src = r#"
var/global/OUT = ""

/datum/passer
    var/density = 0
    var/pass_flags_self = 2
    var/extra = null
    proc/can_pass(req_flags, bonus = 1)
        var/acc = 0
        for(var/i = 1 to 2)
            if(density)
                if(isnull(req_flags) || !(req_flags & pass_flags_self))
                    return 0
            acc += (isnull(extra) ? 0 : extra) + (isnull(bonus) ? 0 : bonus)
        return acc + 1

/datum/passer/wall
    density = 1
    pass_flags_self = 4

/datum/passer/grille
    density = 1
    pass_flags_self = 6

/proc/nullable_math(a, b, c = 10)
    var/acc = 0
    for(var/i = 1 to 2)
        if(isnull(a))
            acc += c
        else
            acc += a
        if(!isnull(b))
            acc += b
    return acc

/world/New()
    var/datum/passer/A = new
    var/datum/passer/wall/W = new
    var/datum/passer/grille/G = new
    // Shape 1 (default), Shape 2 (wall default), Shape 3 (grille default -> slow fallback without bailout)
    var/r1 = A.can_pass(null)
    var/r2 = W.can_pass(4)
    var/r3 = W.can_pass(2)
    var/r4 = G.can_pass(2, 5)
    // Default -> own transition on A, and null -> num -> null transition on extra
    A.density = 1
    A.extra = 7
    var/r5 = A.can_pass(2)
    var/r6 = A.can_pass(null)
    A.extra = null
    var/r7 = A.can_pass(2)
    // Nullable num params: null, 0, non-zero, omitted default
    var/n1 = nullable_math(null, null)
    var/n2 = nullable_math(0, null, 3)
    var/n3 = nullable_math(5, 2, 100)
    var/n4 = nullable_math(null, 4, 20)
    OUT = "[r1]|[r2]|[r3]|[r4]|[r5]|[r6]|[r7]|[n1]|[n2]|[n3]|[n4]"
"#;
        let (vm, _) = assert_three_tier_parity(
            happy_src,
            &["nullable_math"],
            &[("/datum/passer", "can_pass")],
            Some(0),
        );
        assert!(vm.vm_stats.jit_calls >= 11, "jit_calls={}", vm.vm_stats.jit_calls);

        // Bailout safety: non-num overwrite + deleted src must match interpreter identically.
        let bail_src = r#"
var/global/OUT = ""

/datum/box
    var/v = 5
    proc/read_v()
        var/acc = 0
        for(var/i = 1 to 2)
            acc += v
        return acc
    proc/del_then_read()
        var/datum/box/other = new
        other.v = 9
        var/a = other.read_v()
        other.v = "str"
        var/b = "err"
        try
            b = other.read_v()
        catch(var/exception/e)
            b = "caught"
        del(other)
        var/c = isnull(other) ? "null" : "alive"
        return "[a]|[b]|[c]"

/world/New()
    var/datum/box/B = new
    var/h1 = B.read_v()
    var/h2 = B.read_v()
    var/d = B.del_then_read()
    OUT = "[h1]|[h2]|[d]"
"#;
        assert_three_tier_parity(bail_src, &[], &[("/datum/box", "read_v")], Some(2));
    }

    #[test]
    fn d2_math_bitwise_equiv_and_slot_compound_parity() {
        let happy_src = r#"
var/global/OUT = ""

/proc/test_round2(x, step)
    var/r = 0
    for(var/i = 1 to 2)
        r = round(x, step)
    return r

/proc/test_minmax(a, b, c, d)
    var/m1 = min(a, b, c, d)
    var/m2 = max(a, b, c, d)
    if(isnull(m1))
        return isnull(m2) ? -999 : m2
    return isnull(m2) ? -888 : (m1 * 100 + m2)

/proc/test_minmax_raw(a, b, c)
    var/r = min(a, b, c)
    return r

/proc/test_max_raw(a, b, c)
    var/r = max(a, b, c)
    return r

/proc/test_trig_log(x, y, base)
    var/t = tan(x)
    var/a1 = arctan(y)
    var/a2 = arctan(x, y)
    var/l1 = log(base)
    var/l2 = log(base, 100)
    return round(t, 0.01) + round(a1, 0.01) + round(a2, 0.01) + round(l1, 0.01) + round(l2, 0.01)

/proc/test_atan2_only(x, y)
    var/r = 0
    for(var/i = 1 to 2)
        r = arctan(x, y)
    return r

/proc/test_tan_only(deg)
    var/r = 0
    for(var/i = 1 to 2)
        r = tan(deg)
    return r

/proc/test_bitnot(x)
    var/r = 0
    for(var/i = 1 to 2)
        r = ~x
    return r

/proc/test_equiv_num(a, b)
    var/e1 = (a ~= b)
    var/e2 = (a ~! b)
    return e1 * 10 + e2

/proc/test_equiv_obj(datum/A, datum/B)
    var/e1 = (A ~= B)
    var/e2 = (A ~! B)
    return e1 * 10 + e2

/proc/test_compound(x, y)
    var/a = x
    a += y
    a -= 3
    a *= 2
    a /= 4
    var/b = 17
    b %= 5
    var/c = -7.5
    c %%= 2
    var/d = 15
    d &= 6
    d |= 8
    d ^= 3
    var/e = 5
    e <<= 2
    var/f = -1
    f >>= 24
    var/g = null
    g |= 3.7
    var/h = 3.7
    h |= null
    var/k = 5
    k <<= 16777218
    return round(a, 0.01) + b * 10 + c + d * 100 + e + f + g + round(h, 0.1) + k

/world/New()
    // Round(x, step)
    var/r_pos = "[test_round2(2.5, 1)],[test_round2(-2.5, 1)],[test_round2(-0.5, 1)],[test_round2(0.25, 0.1)],[test_round2(1.15, 0.1)],[test_round2(8388607.5, 0.01)]"
    var/r_neg = "[test_round2(7, -5)],[test_round2(-7, -2)],[test_round2(null, 5)]"

    // Min / Max (3+ args + null vs 0 tie breaking + NaN)
    var/mm = "[test_minmax(5, 1, 9, 3)],[test_minmax(-5, -1, null, -2)]"
    var/mn1 = test_minmax_raw(1, null, 2)
    var/mn2 = test_minmax_raw(0, null, 2)
    var/mn3 = test_minmax_raw(null, 0, 2)
    var/mx1 = test_max_raw(null, -1, -2)
    var/mx2 = test_max_raw(null, 0, -2)
    var/mm_null = "[isnull(mn1)]/[mn1],[isnull(mn2)]/[mn2],[isnull(mn3)]/[mn3],[isnull(mx1)]/[mx1],[isnull(mx2)]/[mx2]"

    // Tan / ArcTan(1) / ArcTan(2) all 4 quadrants + zero + cardinals / Log(1) / Log(2)
    var/tl = "[test_trig_log(45, 1, 10)],[test_tan_only(0)],[test_tan_only(180)],[isinf(test_tan_only(90))],[isinf(test_tan_only(270))]"
    var/q = "[test_atan2_only(1, 1)],[test_atan2_only(-1, 1)],[test_atan2_only(-1, -1)],[test_atan2_only(1, -1)],[test_atan2_only(1, 0)],[test_atan2_only(0, 1)],[test_atan2_only(-1, 0)],[test_atan2_only(0, -1)],[test_atan2_only(0, 0)],[test_atan2_only(null, 1)]"

    // BitNot
    var/bn = "[test_bitnot(0)],[test_bitnot(-3)],[test_bitnot(255)],[test_bitnot(null)],[test_bitnot(16777215)]"

    // Equiv / NotEquiv on num/null and obj/matrix
    var/matrix/M_id = matrix()
    var/matrix/M_sc = matrix()
    M_sc.Scale(2, 2)
    var/datum/D1 = new
    var/datum/D2 = new
    var/eq = "[test_equiv_num(5, 5)],[test_equiv_num(5, 6)],[test_equiv_num(0, null)],[test_equiv_num(null, null)],[test_equiv_obj(M_id, null)],[test_equiv_obj(M_sc, null)],[test_equiv_obj(D1, D1)],[test_equiv_obj(D1, D2)],[test_equiv_obj(null, null)]"

    // SlotCompound
    var/sc = "[test_compound(10, 5)],[test_compound(null, 8)]"

    OUT = "[r_pos]|[r_neg]|[mm]|[mm_null]|[tl]|[q]|[bn]|[eq]|[sc]"
"#;
        assert_three_tier_parity(
            happy_src,
            &[
                "test_round2",
                "test_minmax",
                "test_minmax_raw",
                "test_max_raw",
                "test_trig_log",
                "test_atan2_only",
                "test_tan_only",
                "test_bitnot",
                "test_equiv_num",
                "test_equiv_obj",
                "test_compound",
            ],
            &[],
            Some(0),
        );

        // Runtime error bailout parity: round(x, 0), log(<=0), log(1, x), SlotCompound div/mod by 0, large ~x.
        let err_src = r#"
var/global/OUT = ""

/proc/jit_round_err(x, s)
    var/r = 0
    for(var/i = 1 to 2)
        r = round(x, s)
    return r

/proc/jit_log_err(a, b)
    var/r = 0
    for(var/i = 1 to 2)
        r = log(a, b)
    return r

/proc/jit_log1_err(a)
    var/r = 0
    for(var/i = 1 to 2)
        r = log(a)
    return r

/proc/jit_cdiv_err(a, b)
    var/x = a
    x /= b
    return x

/proc/jit_cmod_err(a, b)
    var/x = a
    x %= b
    return x

/proc/jit_bnot_big(a)
    var/r = 0
    for(var/i = 1 to 2)
        r = ~a
    return r

/world/New()
    // Warm up each proc so it compiles to JIT first.
    jit_round_err(5, 1)
    jit_log_err(10, 100)
    jit_log1_err(10)
    jit_cdiv_err(10, 2)
    jit_cmod_err(10, 3)
    jit_bnot_big(5)

    var/e1 = 0
    try
        jit_round_err(5, 0)
    catch(var/exception/e)
        e1 = 1
    var/e2 = 0
    try
        jit_round_err(5, null)
    catch(var/exception/e)
        e2 = 1
    var/e3 = 0
    try
        jit_log_err(1, 10)
    catch(var/exception/e)
        e3 = 1
    var/e4 = 0
    try
        jit_log_err(10, 0)
    catch(var/exception/e)
        e4 = 1
    var/e5 = 0
    try
        jit_log1_err(-1)
    catch(var/exception/e)
        e5 = 1
    var/e6 = 0
    try
        jit_cdiv_err(10, 0)
    catch(var/exception/e)
        e6 = 1
    var/e7 = 0
    try
        jit_cmod_err(10, 0)
    catch(var/exception/e)
        e7 = 1
    var/b_big = jit_bnot_big(2147483904)
    OUT = "[e1][e2][e3][e4][e5][e6][e7]|[b_big]"
"#;
        assert_three_tier_parity(
            err_src,
            &[
                "jit_round_err",
                "jit_log_err",
                "jit_log1_err",
                "jit_cdiv_err",
                "jit_cmod_err",
                "jit_bnot_big",
            ],
            &[],
            None,
        );
    }

    #[test]
    fn d3_nullable_obj_list_predicates_and_tg13_hot_procs() {
        let src = r#"
/world
    maxx = 3
    maxy = 3
    maxz = 1
    turf = /turf/floor

var/global/OUT = ""

/datum/gas_mixture
    var/list/gases = null
    var/temperature = 293.15
    var/volume = 2500
    proc/total_moles()
        var/m = values_sum(gases)
        return m
    proc/return_volume()
        var/v = volume
        return v
    proc/return_pressure()
        if(volume > 0)
            var/m = values_sum(gases)
            return m * 8.31 * temperature / volume
        return 0

/turf/floor
    var/datum/gas_mixture/air = null

/mob/living
/mob/living/silicon
/mob/living/silicon/ai
/mob/living/silicon/ai/malf
/mob/living/carbon/human
/obj/crate

/proc/dmrun_boxes_overlap(list/box_a, list/box_b)
    return box_a && box_b && box_a[1] < box_b[3] && box_b[1] < box_a[3] && box_a[2] < box_b[4] && box_b[2] < box_a[4]

/proc/dmrun_transform_is_non_identity(matrix/M)
    if(!M)
        return 0
    return M.a != 1 || M.b != 0 || M.c != 0 || M.d != 0 || M.e != 1 || M.f != 0

/proc/dmrun_effective_scale(matrix/M)
    if(!M)
        return 1
    var/sx = sqrt(M.a * M.a + M.d * M.d)
    var/sy = sqrt(M.b * M.b + M.e * M.e)
    return max(sx, sy)

/proc/dmrun_is_ai_mob(mob/M)
    var/r = istype(M, /mob/living/silicon/ai)
    return r

/proc/check_obj_ops(atom/A, atom/B)
    var/eq = (A == B)
    var/ne = (A != B)
    var/an = (A == null)
    var/nn = isnull(A)
    var/air_t = A?.loc ? 1 : 0
    return eq * 10000 + ne * 1000 + an * 100 + nn * 10 + air_t

/proc/check_turf_air_temp(turf/floor/T)
    var/datum/gas_mixture/G = T?.air
    if(!G)
        return -1
    return G.temperature

/proc/get_loc_obj(atom/A)
    if(!A)
        return null
    return A.loc

/proc/check_kind_preds(atom/A)
    return isturf(A) * 100000 + ismob(A) * 10000 + isobj(A) * 1000 + isarea(A) * 100 + isloc(A) * 10 + ismovable(A)

/proc/check_scalar_preds(list/L, num_v)
    return isnull(L) * 10000 + islist(L) * 1000 + isnum(num_v) * 100 + istext(num_v) * 10 + ispath(/mob/living)

/proc/check_istype_declared(mob/living/silicon/M, turf/floor/T)
    var/a = istype(M)
    var/b = istype(T.air)
    var/c = istype(M, /mob/living)
    return a * 100 + b * 10 + c

/proc/check_list_len_and_sum(list/L)
    var/n = length(L)
    var/s = values_sum(L)
    return n * 1000 + s

/proc/check_load_src_eq(atom/other)
    var/datum/gas_mixture/G = new
    return isnull(other) ? 0 : 1

/datum/node
    proc/is_same(datum/node/other)
        var/r = (src == other)
        return r

/world/New()
    // 1. dmrun_boxes_overlap (JumpIfFalseKeep on List -> Null vs 0 vs 1)
    var/list/b1 = list(0, 0, 10, 10)
    var/list/b2 = list(5, 5, 15, 15)
    var/list/b3 = list(20, 20, 30, 30)
    var/bo1 = dmrun_boxes_overlap(b1, b2)
    var/bo2 = dmrun_boxes_overlap(b1, b3)
    var/bo3 = dmrun_boxes_overlap(null, b2)
    var/bo4 = dmrun_boxes_overlap(b1, null)
    var/boxes_out = "[bo1],[bo2],[isnull(bo3)],[isnull(bo4)]"

    // 2. Matrix transform procs (nullable Obj + SlotJumpIfFalse + plain fields)
    var/matrix/M_id = matrix()
    var/matrix/M_sc = matrix()
    M_sc.Scale(2, 3)
    var/mat_out = "[dmrun_transform_is_non_identity(null)],[dmrun_transform_is_non_identity(M_id)],[dmrun_transform_is_non_identity(M_sc)],[dmrun_effective_scale(null)],[dmrun_effective_scale(M_sc)]"

    // 3. gas_mixture (LoadInstanceVar -> List -> ValuesSum + assoc/mixed/null/alist)
    var/datum/gas_mixture/GM = new
    GM.gases = list("o2" = 21, "n2" = 79, "bad" = "nope", "nil" = null)
    var/datum/gas_mixture/GM_empty = new
    GM_empty.gases = list()
    var/datum/gas_mixture/GM_null = new
    var/datum/gas_mixture/GM_alist = new
    GM_alist.gases = alist("co2" = 10, "o2" = 5)
    var/gas_out = "[GM.total_moles()],[GM.return_volume()],[round(GM.return_pressure(), 0.01)],[GM_empty.total_moles()],[GM_null.total_moles()],[GM_alist.total_moles()]"

    // 4. dmrun_is_ai_mob + istype (exact, subtype, unrelated, null, deleted)
    var/mob/living/silicon/ai/AI = new
    var/mob/living/silicon/ai/malf/MALF = new
    var/mob/living/carbon/human/HUM = new
    var/mob/living/silicon/ai/DEAD_AI = new
    del(DEAD_AI)
    var/ai_out = "[dmrun_is_ai_mob(AI)],[dmrun_is_ai_mob(MALF)],[dmrun_is_ai_mob(HUM)],[dmrun_is_ai_mob(null)],[dmrun_is_ai_mob(DEAD_AI)]"

    // 5. Obj equality, LoadSrc, Obj-returning field reads (T.air, M.loc), JIT_OK_OBJ return
    var/turf/floor/T1 = locate(1, 1, 1)
    var/turf/floor/T2 = locate(2, 1, 1)
    T1.air = GM
    AI.loc = T1
    var/obj/crate/CR = new(T1)
    var/atom/movable/MV = new(T1)
    var/area/AR = T1.loc
    var/datum/node/N1 = new
    var/datum/node/N2 = new
    var/obj_out = "[check_obj_ops(AI, AI)],[check_obj_ops(AI, HUM)],[check_obj_ops(null, AI)],[check_obj_ops(DEAD_AI, null)],[check_turf_air_temp(T1)],[check_turf_air_temp(T2)],[check_turf_air_temp(null)],[get_loc_obj(AI) == T1],[isnull(get_loc_obj(null))],[N1.is_same(N1)],[N1.is_same(N2)]"

    // 6. Kind predicates (turf, mob, obj, movable, area, datum, null, deleted) + scalar preds + istype(1)
    var/kp = "[check_kind_preds(T1)],[check_kind_preds(AI)],[check_kind_preds(CR)],[check_kind_preds(MV)],[check_kind_preds(AR)],[check_kind_preds(GM)],[check_kind_preds(null)],[check_kind_preds(DEAD_AI)]"
    var/sp = "[check_scalar_preds(b1, 5)],[check_scalar_preds(null, null)],[check_istype_declared(AI, T1)],[check_istype_declared(HUM, T2)],[check_istype_declared(null, T1)]"

    // 7. length(L) and values_sum(L) on plain list, alist, empty, null
    var/ls = "[check_list_len_and_sum(GM.gases)],[check_list_len_and_sum(GM_alist.gases)],[check_list_len_and_sum(list())],[check_list_len_and_sum(null)]"

    OUT = "[boxes_out]|[mat_out]|[gas_out]|[ai_out]|[obj_out]|[kp]|[sp]|[ls]"
"#;
        assert_three_tier_parity(
            src,
            &[
                "dmrun_boxes_overlap",
                "dmrun_transform_is_non_identity",
                "dmrun_effective_scale",
                "dmrun_is_ai_mob",
                "check_obj_ops",
                "check_turf_air_temp",
                "get_loc_obj",
                "check_kind_preds",
                "check_scalar_preds",
                "check_istype_declared",
                "check_list_len_and_sum",
            ],
            &[
                ("/datum/gas_mixture", "total_moles"),
                ("/datum/gas_mixture", "return_volume"),
                ("/datum/gas_mixture", "return_pressure"),
                ("/datum/node", "is_same"),
            ],
            Some(0),
        );
    }

    #[test]
    fn d4_switch_and_inline_coords_parity() {
        let src = r#"
/world
    maxx = 4
    maxy = 4
    maxz = 2

var/global/OUT = ""

/area/empty_room
/datum/point
    var/x = 42
    var/y = 99
    var/z = 7

/proc/switch_table_fn(dir)
    switch(dir)
        if(1)
            return 10
        if(2)
            return 20
        if(4)
            return 40
        if(8)
            return 80
        if(0)
            return 100
        if(null)
            return -1
        else
            return 999

/proc/switch_range_fn(v, lo, hi)
    switch(v)
        if(lo to hi)
            return 1
        if(-10 to -1)
            return 2
        if(100)
            return 3
        if(null)
            return 4
        else
            return 0

/proc/sum_turf_coords(list/turfs)
    var/acc = 0
    for(var/turf/T in turfs)
        acc += T.x * 100 + T.y * 10 + T.z
    return acc

/proc/read_any_xyz(atom/A)
    var/vx = A.x
    var/vy = A.y
    var/vz = A.z
    if(isnull(vx))
        return -1
    return vx * 100 + vy * 10 + vz

/world/New()
    // SwitchTable: dirs, 0, -0.0, null, unmatched, NaN
    var/neg_zero = -0.0
    var/inf = 1.#INF
    var/nan = inf - inf
    var/st = "[switch_table_fn(1)],[switch_table_fn(2)],[switch_table_fn(4)],[switch_table_fn(8)],[switch_table_fn(0)],[switch_table_fn(neg_zero)],[switch_table_fn(null)],[switch_table_fn(5)],[switch_table_fn(nan)]"

    // SwitchMatchExact + SwitchMatchRange: null must NOT match range even when 0 is inside [-5, 5]!
    var/sr = "[switch_range_fn(3, 1, 5)],[switch_range_fn(1, 1, 5)],[switch_range_fn(5, 1, 5)],[switch_range_fn(-3, 1, 5)],[switch_range_fn(100, 1, 5)],[switch_range_fn(null, -5, 5)],[switch_range_fn(0, null, 5)],[switch_range_fn(50, 1, 5)]"

    // Inline Turf x/y/z, Movable x/y/z (on turf + nullspace), Area x/y/z (populated + empty), Datum x/y/z
    var/turf/T1 = locate(2, 3, 1)
    var/turf/T2 = locate(4, 1, 2)
    var/list/ts = list(T1, T2)
    var/obj/O_on = new(T1)
    var/obj/O_nil = new
    var/area/A_pop = T1.loc
    var/area/empty_room/A_emp = new
    var/datum/point/P = new
    var/co = "[sum_turf_coords(ts)],[read_any_xyz(T1)],[read_any_xyz(T2)],[read_any_xyz(O_on)],[read_any_xyz(O_nil)],[read_any_xyz(A_pop)],[read_any_xyz(A_emp)],[read_any_xyz(P)]"

    OUT = "[st]|[sr]|[co]"
"#;
        assert_three_tier_parity(
            src,
            &[
                "switch_table_fn",
                "switch_range_fn",
                "sum_turf_coords",
                "read_any_xyz",
            ],
            &[],
            Some(0),
        );

        // Verify `null.x` bails and raises the exact DM runtime error!
        let err_src = r#"
/world
    maxx = 2
    maxy = 2
    maxz = 1
var/global/OUT = ""
/proc/read_x(atom/A)
    var/r = 0
    for(var/i = 1 to 2)
        r = A.x
    return r
/world/New()
    var/turf/T = locate(2, 1, 1)
    var/a = read_x(T)
    var/caught = 0
    try
        read_x(null)
    catch(var/exception/e)
        caught = 1
    OUT = "[a]|[caught]"
"#;
        assert_three_tier_parity(err_src, &["read_x"], &[], Some(2));
    }
}
