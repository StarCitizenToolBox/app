//! Host extensions: composable units of host capabilities that a `Runtime` installs once and every run gets.
//!
//! An extension contributes host globals, module specifier aliases and precompiled boot modules (a `std.js`).
//! Boot modules run synchronously, once per runtime, and the VM state they leave behind is cached in a
//! [`BootImage`] that each later run clones, so the cost of interpreting the standard library is paid once.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::accessors::Read;
use crate::bytecode::{FuncProto, ModuleSource, TemplateSite};
use crate::object::{Atom, Obj, SYM_LAST};
use crate::strings::{BaseStrings, StrId, Strings};
use crate::value::{Id, Slot, Value};
use crate::vm::{Names, Realm, Vm};
use crate::{CompiledModule, Diagnostic, DiagnosticKind, HostValue, Limits, Run};

/// A composable unit of host capabilities registered on a [`Runtime`](crate::Runtime) via
/// [`Runtime::extension`](crate::Runtime::extension).
pub trait Extension: Send + Sync {
    /// Host globals contributed for each run (and on resume).
    fn globals(&self, _run: &Run) -> Vec<(String, HostValue)> {
        Vec::new()
    }

    /// Module specifier aliases mapped to global names, e.g. `("std:fs", "fs")`.
    fn modules(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Precompiled JS modules installed before user code runs (e.g. `std.js`).
    ///
    /// Each boot module runs synchronously once per [`Runtime`](crate::Runtime) with no per-run
    /// host globals installed yet, and the resulting VM state is cached. If a boot module returns
    /// an object, its own enumerable string properties are bound as globals visible to subsequent
    /// boot modules and user code. Functions and methods exported by boot modules may reference
    /// host globals lazily at call time; those slots are bound when each run starts or resumes.
    fn boot_modules(&self) -> Vec<CompiledModule> {
        Vec::new()
    }

    /// Optional canonical capability scope digest folded into snapshot `hosts_id`.
    fn scope_id(&self) -> Option<String> {
        None
    }
}

/// The VM state a run of the boot modules left behind, cached once per runtime and shared
/// copy-on-write across runs (`Arc<BaseStrings>` and `Arc<[Obj]>`).
pub(crate) struct BootImage {
    pub atoms: Arc<BaseStrings>,
    pub heap_objs: Arc<[Obj]>,
    pub heap_weak: bool,
    pub cells: Vec<Slot>,
    pub realm: Realm,
    pub names: Names,
    pub global_map: FxHashMap<Atom, Value>,
    pub char_strs: std::borrow::Cow<'static, [StrId]>,
    pub protos: Vec<Arc<FuncProto>>,
    pub consts: Vec<Slot>,
    pub templates: Vec<TemplateSite>,
    pub template_objs: Vec<Option<Id>>,
    pub globals: Vec<Value>,
    pub global_names: Vec<Atom>,
    pub loaded_sources: Vec<Arc<ModuleSource>>,
    pub bigints: crate::builtins::bigint::Interned,
    pub arrays_walked: bool,
    pub digest: String,
}

/// `BootImage` is shared between a runtime's threads, exactly as the fresh runtime's own image is (`Heap` already
/// lives in a `static`).
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<BootImage>();
};

/// A deterministic 16-hex FNV-1a digest of the boot modules, for snapshot `hosts_id` folding and cache keys.
pub(crate) fn boot_modules_digest(modules: &[CompiledModule]) -> String {
    fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        h
    }
    let mut h = 0xcbf2_9ce4_8422_2325;
    h = fnv(h, &(modules.len() as u64).to_le_bytes());
    for m in modules {
        let name = m.name();
        h = fnv(h, &(name.len() as u64).to_le_bytes());
        h = fnv(h, name.as_bytes());
        let code = m.code();
        h = fnv(h, &(code.len() as u64).to_le_bytes());
        h = fnv(h, code.as_bytes());
        h = fnv(h, crate::snapshot::bytecode_hash(m.parts().0).as_bytes());
        // Only TypeScript modules fold this in, so JavaScript-only boot digests stay as they were.
        if m.is_typescript() {
            h = fnv(h, b"ts");
        }
        // Stripped modules omit source text (`code == ""`), so fold full bytecode, constant values,
        // and strings to prevent identity collisions between stripped boot modules.
        if m.is_source_stripped() {
            h = fnv(h, b"stripped");
            if m.line_offset() > 0 {
                h = fnv(h, &m.line_offset().to_le_bytes());
            }
            let (program, atoms) = m.parts();
            h = fnv(
                h,
                crate::snapshot::stripped_module_hash(program, atoms).as_bytes(),
            );
        }
    }
    format!("{h:016x}")
}

impl BootImage {
    /// Runs `modules` synchronously in a fresh VM and caches the state they leave behind.
    pub(crate) fn build(modules: &[CompiledModule]) -> Result<Arc<BootImage>, Diagnostic> {
        let mut atoms = Strings::fresh();
        atoms.gc_limit = usize::MAX;
        let mut vm = Vm::new(crate::host::RunHost::bare(), Limits::default(), atoms);
        // Prevent incremental GC from running mid-boot so the cached boot heap is dense and idle.
        vm.disable_gc();
        vm.setup();
        // Deep JS in a boot module needs a valid stack guard, as a run's own driver sets up.
        let probe = 0u8;
        vm.stack_base = &probe as *const u8 as usize;
        vm.stack_budget = crate::run::RUN_STACK_BUDGET;

        for module in modules {
            let entry_idx = match vm.load_module(module) {
                Ok(idx) => idx,
                Err(e) => {
                    if let Some((kind, message)) = vm.fatal.take() {
                        return Err(crate::run::fatal_diagnostic(&vm, "", kind, message));
                    }
                    return Err(crate::run::diagnose(&mut vm, &e, ""));
                }
            };
            let entry = module_entry(&mut vm, entry_idx);
            let result = match vm.call(&entry, Value::Undef, &[]) {
                Ok(v) => v,
                Err(e) => {
                    if let Some((kind, message)) = vm.fatal.take() {
                        return Err(crate::run::fatal_diagnostic(&vm, "", kind, message));
                    }
                    return Err(crate::run::diagnose(&mut vm, &e, ""));
                }
            };
            if let Some((kind, message)) = vm.fatal.take() {
                return Err(crate::run::fatal_diagnostic(&vm, "", kind, message));
            }
            // A boot module that returns an object binds its own enumerable string properties as globals.
            if let Value::Obj(id) = result {
                install_exports(&mut vm, id)?;
            }
        }
        if let Some((kind, message)) = vm.fatal.take() {
            return Err(crate::run::fatal_diagnostic(&vm, "", kind, message));
        }
        if !vm.jobs.is_empty() {
            return Err(Diagnostic {
                kind: DiagnosticKind::ExecutionFailure,
                message: "Boot module left pending microtask jobs.".into(),
                location: None,
                suggestions: Vec::new(),
            });
        }

        let heap_objs = vm
            .heap
            .flatten_for_boot(&vm.shapes)
            .map_err(|msg| Diagnostic {
                kind: DiagnosticKind::ExecutionFailure,
                message: msg.into(),
                location: None,
                suggestions: Vec::new(),
            })?;
        let heap_weak = vm.heap.weak;
        let loaded_sources = vm.loaded_code.take().map(|s| s.sources).unwrap_or_default();
        Ok(Arc::new(BootImage {
            atoms: std::mem::replace(&mut vm.atoms, Strings::new()).into_base(),
            heap_objs,
            heap_weak,
            cells: std::mem::take(&mut vm.cells),
            realm: std::mem::take(&mut vm.realm),
            names: vm.names.clone(),
            global_map: std::mem::take(&mut vm.global_map),
            char_strs: std::mem::replace(&mut vm.char_strs, std::borrow::Cow::Borrowed(&[])),
            protos: std::mem::take(&mut vm.protos),
            consts: std::mem::take(&mut vm.consts),
            templates: vm.templates_ref().to_vec(),
            template_objs: vm.template_objs_ref().clone(),
            globals: std::mem::take(&mut vm.globals),
            global_names: std::mem::take(&mut vm.global_names),
            loaded_sources,
            bigints: std::mem::take(&mut vm.bigints),
            arrays_walked: vm.arrays_walked,
            digest: boot_modules_digest(modules),
        }))
    }
}

/// The entry closure of a loaded module's program, as `session::make_module_entry` builds it.
fn module_entry(vm: &mut Vm, entry_idx: usize) -> Value {
    let proto = vm.protos[entry_idx].clone();
    let fp = vm.realm.function_proto;
    Value::Obj(vm.alloc(Obj::new(
        Some(fp),
        crate::object::Kind::Closure(Box::new(crate::object::Closure {
            proto,
            upvals: vm.no_upvals.clone(),
            this: Slot::UNDEF,
            home: Slot::UNDEF,
            fields: Slot::UNDEF,
        })),
    )))
}

/// Binds `id`'s own enumerable string properties as globals, updating the global slots already made for them.
fn install_exports(vm: &mut Vm, id: Id) -> Result<(), Diagnostic> {
    let target = Value::Obj(id);
    for key in vm.own_keys(id) {
        if key <= SYM_LAST {
            continue;
        }
        if !vm.own_slot(id, key).is_some_and(|slot| slot.enumerable) {
            continue;
        }
        let value = match vm.op_read(&target, key) {
            Ok(Read::Value(v)) => v,
            Ok(Read::Getter(g)) => match vm.call(&g, target, &[]) {
                Ok(v) => v,
                Err(e) => return Err(crate::run::diagnose(vm, &e, "")),
            },
            Err(e) => return Err(crate::run::diagnose(vm, &e, "")),
        };
        vm.global_map.insert(key, value);
        for (slot, &name) in vm.globals.iter_mut().zip(vm.global_names.iter()) {
            if name == key {
                *slot = value;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "compiler"))]
mod tests {
    use super::*;

    fn module(code: &str, name: &str) -> CompiledModule {
        crate::run::compile_module(code, name, false, 0, 1 << 20).unwrap()
    }

    #[test]
    fn boot_modules_run_and_their_exports_become_globals() {
        let m = module("const hidden = 7; ({ a: 1, b: 'hi' });", "std.js");
        let img = BootImage::build(&[m]).unwrap();
        assert_eq!(img.digest.len(), 16);
        assert!(!img.heap_objs.is_empty());
        let a = img.atoms.lookup("a").expect("export bound as a global");
        assert!(matches!(img.global_map.get(&a), Some(Value::Num(n)) if *n == 1.0));
        let b = img.atoms.lookup("b").expect("export bound as a global");
        assert!(matches!(img.global_map.get(&b), Some(Value::Str(_))));
        // A hidden top-level binding is not exported.
        assert!(
            img.atoms
                .lookup("hidden")
                .is_none_or(|k| !img.global_map.contains_key(&k))
        );

        // The cached heap shares copy-on-write across independent runs.
        let one = crate::collector::Heap::from_boot(&img.heap_objs, img.heap_weak);
        let two = crate::collector::Heap::from_boot(&img.heap_objs, img.heap_weak);
        assert_eq!(one.len(), img.heap_objs.len());
        assert_eq!(two.len(), one.len());
    }

    #[test]
    fn a_boot_module_error_is_a_diagnostic() {
        let m = module("throw new RangeError('nope');", "std.js");
        let err = match BootImage::build(&[m]) {
            Ok(_) => panic!("expected a diagnostic"),
            Err(e) => e,
        };
        assert!(err.message.to_string_lossy().contains("nope"));
    }

    #[test]
    fn the_digest_is_deterministic_and_order_sensitive() {
        let a = module("1 + 1;", "a.js");
        let b = module("2 + 2;", "b.js");
        assert_eq!(
            boot_modules_digest(std::slice::from_ref(&a)),
            boot_modules_digest(std::slice::from_ref(&a))
        );
        assert_ne!(
            boot_modules_digest(std::slice::from_ref(&a)),
            boot_modules_digest(std::slice::from_ref(&b))
        );
        assert_ne!(
            boot_modules_digest(&[a.clone(), b.clone()]),
            boot_modules_digest(&[b, a])
        );
    }

    #[test]
    fn stripped_boot_modules_differing_only_in_string_constants_have_distinct_digests() {
        let red_full = module("return { color: \"red\" };", "theme.js");
        let tan_full = module("return { color: \"tan\" };", "theme.js");
        let red = CompiledModule::from_bytes(&red_full.to_bytes_stripped()).expect("red stripped");
        let tan = CompiledModule::from_bytes(&tan_full.to_bytes_stripped()).expect("tan stripped");
        assert!(red.is_source_stripped());
        assert!(tan.is_source_stripped());
        assert_eq!(red.code(), "");
        assert_eq!(tan.code(), "");

        let d_red = boot_modules_digest(std::slice::from_ref(&red));
        let d_tan = boot_modules_digest(std::slice::from_ref(&tan));
        assert_eq!(d_red, boot_modules_digest(std::slice::from_ref(&red)));
        assert_ne!(
            d_red, d_tan,
            "stripped boot modules differing only in string constants must not collide"
        );
        // Stripped vs unstripped of the same module also stay distinct.
        assert_ne!(d_red, boot_modules_digest(&[red_full]));

        // Snapshot saved under stripped `red` boot module must be refused by stripped `tan` runtime.
        let rt_red = crate::Runtime::make().boot_modules([red.clone()]);
        let rt_tan = crate::Runtime::make().boot_modules([tan]);
        let (sess_red, init) = rt_red.session(
            "return { get: () => color };",
            &crate::ProgramOptions::new(),
        );
        assert!(init.result.is_ok(), "init: {init:?}");
        let snap = sess_red.save().expect("save with stripped boot module");
        let bytes = crate::to_bytes(&snap);
        let decoded = crate::from_bytes(&bytes).expect("decode snapshot");

        let mut restored_same = rt_red
            .restore_session(&decoded)
            .expect("restore under identical stripped boot module");
        assert_eq!(
            restored_same.call("get", &[]).json().expect("call get"),
            serde_json::json!("red")
        );
        assert!(
            rt_tan.restore_session(&decoded).is_err(),
            "restore under different stripped boot module must fail hosts_id check"
        );
    }

    #[test]
    fn cow_boot_heap_shares_until_write_and_preserves_props_sharing() {
        let boot_src = r#"
            const bigConfig = {};
            const untouched = {};
            for (let i = 0; i < 20; i++) {
                bigConfig["k" + i] = i;
                untouched["u" + i] = i * 10;
            }
            const joined = "boot_" + "value";
            const lone = "\uD800";
            return { bigConfig, untouched, joined, lone };
        "#;
        let boot_mod = module(boot_src, "cow_boot.js");
        let img = BootImage::build(std::slice::from_ref(&boot_mod)).unwrap();

        let big_atom = img.atoms.lookup("bigConfig").expect("bigConfig atom");
        let unt_atom = img.atoms.lookup("untouched").expect("untouched atom");
        let Value::Obj(big_id) = img.global_map[&big_atom] else {
            panic!("expected bigConfig object");
        };
        let Value::Obj(unt_id) = img.global_map[&unt_atom] else {
            panic!("expected untouched object");
        };

        // Frozen boot objects store non-empty (2+ prop) properties as Props::Boot(Arc<BootProps>).
        assert!(matches!(
            img.heap_objs[big_id as usize].props,
            crate::object::Props::Boot(_)
        ));
        let boot_big_idx = img.heap_objs[big_id as usize]
            .props
            .index_ptr()
            .expect("bigConfig has hash index");
        let boot_unt_idx = img.heap_objs[unt_id as usize]
            .props
            .index_ptr()
            .expect("untouched has hash index");
        let boot_unt_props = match &img.heap_objs[unt_id as usize].props {
            crate::object::Props::Boot(arc) => Arc::clone(arc),
            _ => panic!("expected Props::Boot on untouched"),
        };

        // Two heaps share the exact same Arc<[Obj]> until one calls slot_mut(i < base).
        let mut one = crate::collector::Heap::from_boot(&img.heap_objs, img.heap_weak);
        let two = crate::collector::Heap::from_boot(&img.heap_objs, img.heap_weak);
        assert!(Arc::ptr_eq(
            one.boot_base().expect("one shares Base::Boot"),
            &img.heap_objs
        ));
        assert!(Arc::ptr_eq(
            two.boot_base().expect("two shares Base::Boot"),
            &img.heap_objs
        ));

        let mut shapes = crate::shape::ShapeTable::default();
        // Immutable reads keep Base::Boot shared.
        assert_eq!(one[big_id as usize].props.len(&shapes), 20);
        assert!(one.boot_base().is_some());

        // Writing to a base object materializes Base::Own on `one` only, while `untouched`
        // keeps sharing Props::Boot via Arc and `two` stays Base::Boot.
        let extra_atom = img.atoms.lookup("joined").expect("joined atom");
        one[big_id as usize].props.insert(
            extra_atom,
            Value::Num(999.0),
            crate::object::DEFAULT_FLAGS,
            &mut shapes,
        );
        assert!(one.boot_base().is_none());
        assert!(Arc::ptr_eq(
            two.boot_base().expect("two still shares Base::Boot"),
            &img.heap_objs
        ));
        assert!(matches!(
            one[big_id as usize].props,
            crate::object::Props::Dict(_)
        ));
        assert_ne!(one[big_id as usize].props.index_ptr(), Some(boot_big_idx));
        assert_eq!(one[big_id as usize].props.len(&shapes), 21);
        assert_eq!(two[big_id as usize].props.len(&shapes), 20);
        assert_eq!(img.heap_objs[big_id as usize].props.len(&shapes), 20);
        match &one[unt_id as usize].props {
            crate::object::Props::Boot(arc) => assert!(Arc::ptr_eq(arc, &boot_unt_props)),
            _ => panic!("untouched should still share Props::Boot after own_base"),
        }
        assert_eq!(one[unt_id as usize].props.index_ptr(), Some(boot_unt_idx));

        // End-to-end: JS execution, JSON.stringify, CompiledModule loading, and snapshot
        // save/restore stay isolated and consistent across runs sharing the BootImage.
        let rt = crate::Runtime::make().boot_modules([boot_mod]);
        let helper = rt
            .compile_module(
                r#"const tag = "mod_tag"; return [tag, bigConfig.k5 + untouched.u2];"#,
                "helper.js",
            )
            .expect("compile helper");
        let (mut s1, init1) = rt.session(
            r#"
            bigConfig.k0 = 777;
            const snapStr = JSON.stringify(untouched);
            return {
                check() {
                    return [
                        bigConfig.k0,
                        joined,
                        lone.charCodeAt(0),
                        snapStr.includes('"u19":190'),
                    ];
                },
            };
            "#,
            &crate::ProgramOptions::new(),
        );
        assert!(init1.result.is_ok());
        let eval_out = s1.eval_compiled(&helper).json().expect("eval helper");
        assert_eq!(eval_out, serde_json::json!(["mod_tag", 25]));

        let saved = s1.save().expect("save session");
        let bytes = crate::to_bytes(&saved);
        let decoded = crate::from_bytes(&bytes).expect("decode snapshot");
        let mut restored = rt.restore_session(&decoded).expect("restore session");
        let r1 = restored.call("check", &[]).json().expect("restored check");
        assert_eq!(r1, serde_json::json!([777, "boot_value", 0xD800, true]));

        // A second independent run sees the original unmutated boot objects and clean JSON walk.
        let out2 = rt
            .execute(r#"return [bigConfig.k0, JSON.stringify(bigConfig).includes('"k0":0')];"#)
            .json()
            .expect("independent run");
        assert_eq!(out2, serde_json::json!([0, true]));
    }

    #[test]
    fn boot_weak_map_gc_json_stringify_rollover_and_sealed_arena_keep_boot_shared() {
        let boot_src = r#"
            const bootKey = { tag: "k" };
            const wm = new WeakMap();
            wm.set(bootKey, { val: 42 });
            const cfg = { a: 1, b: [2, 3], nested: { c: 4 } };
            return { bootKey, wm, cfg };
        "#;
        let boot_mod = module(boot_src, "boot_shared.js");
        let rt = crate::Runtime::make().boot_modules([boot_mod]);

        let mut session = rt
            .live_session(
                r#"const entry = "entry_lit"; return entry;"#,
                &crate::ProgramOptions::new(),
            )
            .expect("live session");

        // Entry short literals are sealed off so runtime allocations never grow and pin grow[0].
        assert!(session.vm().heap.boot_base().is_some());
        assert_eq!(session.vm().atoms.arena, crate::strings::NO_GROW);

        // Full GC (including SweepWeak over boot WeakMap) must not materialize Base::Own.
        session.collect_garbage();
        assert!(
            session.vm().heap.boot_base().is_some(),
            "full GC with boot WeakMap must keep Base::Boot shared"
        );
        let wm_val = session
            .enter(|ctx| {
                let v = ctx
                    .eval_module("return wm.get(bootKey).val;", "check_wm.js")
                    .expect("eval wm");
                v.as_f64()
            })
            .expect("enter wm");
        assert_eq!(wm_val, Some(42.0));
        assert!(session.vm().heap.boot_base().is_some());

        // JSON.stringify on boot objects (including revisits) keeps Base::Boot shared.
        let s1 = session
            .enter(|ctx| {
                let v = ctx
                    .eval_module("return JSON.stringify([cfg, cfg]);", "stringify1.js")
                    .expect("eval stringify1");
                ctx.text(v).map(|s| s.into_owned())
            })
            .expect("enter stringify1");
        assert_eq!(
            s1.as_deref(),
            Some(r#"[{"a":1,"b":[2,3],"nested":{"c":4}},{"a":1,"b":[2,3],"nested":{"c":4}}]"#)
        );
        assert!(
            session.vm().heap.boot_base().is_some(),
            "JSON.stringify on boot objects must keep Base::Boot shared"
        );

        // Stamp rollover at json_walks == u32::MAX also keeps Base::Boot shared.
        session.vm_mut().json_walks = u32::MAX;
        let s2 = session
            .enter(|ctx| {
                let v = ctx
                    .eval_module("return JSON.stringify(cfg);", "stringify2.js")
                    .expect("eval stringify2");
                ctx.text(v).map(|s| s.into_owned())
            })
            .expect("enter stringify2");
        assert_eq!(s2.as_deref(), Some(r#"{"a":1,"b":[2,3],"nested":{"c":4}}"#));
        assert_eq!(session.vm().json_walks, 1);
        assert!(
            session.vm().heap.boot_base().is_some(),
            "JSON.stringify rollover at u32::MAX must keep Base::Boot shared"
        );
    }
}
