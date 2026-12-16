#![feature(rustc_private)]

extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

use std::collections::HashMap;

use clippy_utils::diagnostics::span_lint_and_help;
use clippy_utils::macros::macro_backtrace;
use clippy_utils::paths::{PathNS, lookup_path_str};
use rustc_hir::{Expr, ExprKind, Node, UnOp};
use rustc_lint::{LateContext, LateLintPass, LintStore};
use rustc_middle::ty;
use rustc_session::{Session, declare_lint, impl_lint_pass};
use rustc_span::def_id::DefId;
use rustc_span::sym;

dylint_linting::dylint_library!();

mod hash_order;

declare_lint! {
    pub SV_CORE_HOST_INPUT, Deny, "a Core reads an input from the host", report_in_external_macro
}
declare_lint! {
    pub SV_CORE_DEBUG_MUTATION, Deny, "conditionally formatting a Core debug line mutates state",
    report_in_external_macro
}
declare_lint! {
    pub SV_CORE_UNORDERED_ITERATION, Warn, "a Core consumes hash collection iteration order",
    report_in_external_macro
}

#[unsafe(no_mangle)]
pub fn register_lints(_: &Session, store: &mut LintStore) {
    store.register_lints(&[SV_CORE_HOST_INPUT, SV_CORE_DEBUG_MUTATION, SV_CORE_UNORDERED_ITERATION]);
    store.register_late_pass(|_| Box::<CoreChecks>::default());
}

#[derive(Clone, Copy)]
enum Input {
    Clock,
    Entropy,
    Host,
    Thread,
    DebugMutation,
}

impl Input {
    fn help(self) -> &'static str {
        match self {
            Self::Clock => "use tx.ref_tx_time_ns() or a time recorded in the command",
            Self::Entropy => "supply random values in the command or use a generator seeded from replicated inputs",
            Self::Host => "supply the value in Core configuration, a command, or replicated state",
            Self::Thread => "execute the work within the Core transaction",
            Self::DebugMutation => "perform the operation before sv_debug! and log the resulting value",
        }
    }
}

// Resolve public paths to definitions once per crate. This covers aliases, re-exports,
// inherent methods and function items assigned to a variable before being called.
const INPUTS: &[(&str, &[&str], Input)] = &[
    ("std::time::SystemTime", &["now", "elapsed"], Input::Clock),
    ("std::time::Instant", &["now", "elapsed"], Input::Clock),
    ("chrono::Utc", &["now"], Input::Clock),
    ("chrono::Local", &["now"], Input::Clock),
    ("time::OffsetDateTime", &["now_utc", "now_local"], Input::Clock),
    ("rand", &["rng", "thread_rng", "random", "random_range", "random_bool", "random_ratio"], Input::Entropy),
    ("rand_core::SeedableRng", &["from_entropy", "from_os_rng", "try_from_os_rng"], Input::Entropy),
    ("rand_core", &["OsRng"], Input::Entropy),
    ("std::hash::RandomState", &["new"], Input::Entropy),
    ("getrandom", &["getrandom", "fill", "fill_uninit", "u32", "u64"], Input::Entropy),
    ("uuid::Uuid", &["new_v4", "now_v1", "now_v6", "now_v7"], Input::Entropy),
    (
        "std::env",
        &["var", "var_os", "vars", "vars_os", "args", "args_os", "current_dir", "current_exe", "home_dir", "temp_dir"],
        Input::Host,
    ),
    (
        "std::fs",
        &[
            "read",
            "read_to_string",
            "read_dir",
            "read_link",
            "metadata",
            "symlink_metadata",
            "exists",
            "canonicalize",
            "write",
            "copy",
            "rename",
            "remove_file",
            "create_dir",
            "create_dir_all",
            "remove_dir",
            "remove_dir_all",
        ],
        Input::Host,
    ),
    ("std::fs::File", &["open", "create", "create_new"], Input::Host),
    ("std::fs::OpenOptions", &["open"], Input::Host),
    (
        "std::path::Path",
        &[
            "exists",
            "try_exists",
            "is_file",
            "is_dir",
            "is_symlink",
            "metadata",
            "symlink_metadata",
            "canonicalize",
            "read_link",
            "read_dir",
        ],
        Input::Host,
    ),
    ("std::net::TcpStream", &["connect", "connect_timeout"], Input::Host),
    ("std::net::TcpListener", &["bind"], Input::Host),
    ("std::net::UdpSocket", &["bind"], Input::Host),
    ("std::net::ToSocketAddrs", &["to_socket_addrs"], Input::Host),
    ("std::os::unix::net::UnixStream", &["connect"], Input::Host),
    ("std::process", &["id"], Input::Host),
    ("std::process::Command", &["spawn", "status", "output"], Input::Host),
    ("std::thread", &["available_parallelism"], Input::Host),
    ("std::thread", &["spawn"], Input::Thread),
    ("std::thread::Builder", &["spawn", "spawn_scoped"], Input::Thread),
    ("std::thread::Scope", &["spawn"], Input::Thread),
    ("std::io", &["stdin"], Input::Host),
    ("core::cell::Cell", &["set", "replace", "take", "swap", "update"], Input::DebugMutation),
    (
        "core::cell::RefCell",
        &["borrow_mut", "try_borrow_mut", "replace", "replace_with", "swap", "take"],
        Input::DebugMutation,
    ),
];

#[derive(Default)]
struct CoreChecks {
    inputs: HashMap<DefId, (Input, String)>,
    random_state: Option<DefId>,
    hash_order: hash_order::HashOrder,
}

impl_lint_pass!(CoreChecks => [SV_CORE_HOST_INPUT, SV_CORE_DEBUG_MUTATION, SV_CORE_UNORDERED_ITERATION]);

impl CoreChecks {
    fn register_inputs(&mut self, cx: &LateContext<'_>, module: &str, items: &[&str], input: Input) {
        for item in items {
            let path = format!("{module}::{item}");
            for id in lookup_path_str(cx.tcx, PathNS::Value, &path) {
                self.inputs.insert(id, (input, path.clone()));
            }
        }
    }
}

impl<'tcx> LateLintPass<'tcx> for CoreChecks {
    fn check_crate(&mut self, cx: &LateContext<'tcx>) {
        self.random_state = lookup_path_str(cx.tcx, PathNS::Type, "std::hash::RandomState").into_iter().next();
        for &(module, items, input) in INPUTS {
            self.register_inputs(cx, module, items, input);
        }
        // The pinned compiler defines the integer atomics as aliases of Atomic<T>.
        for atomic in ["Atomic", "AtomicBool", "AtomicPtr"] {
            self.register_inputs(
                cx,
                &format!("core::sync::atomic::{atomic}"),
                &[
                    "store",
                    "swap",
                    "compare_exchange",
                    "compare_exchange_weak",
                    "fetch_add",
                    "fetch_sub",
                    "fetch_and",
                    "fetch_nand",
                    "fetch_or",
                    "fetch_xor",
                    "fetch_max",
                    "fetch_min",
                    "fetch_not",
                    "fetch_update",
                    "try_update",
                    "update",
                    "fetch_ptr_add",
                    "fetch_ptr_sub",
                    "fetch_byte_add",
                    "fetch_byte_sub",
                ],
                Input::DebugMutation,
            );
        }
        self.hash_order.resolve(cx);
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        let def = match expr.kind {
            ExprKind::Path(ref path) => cx.qpath_res(path, expr.hir_id).opt_def_id(),
            ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
            _ => None,
        };
        let input = def.and_then(|id| self.inputs.get(&id)).map(|(input, path)| (*input, path.as_str()));
        let input = input.or_else(|| {
            if def.is_some_and(|id| cx.tcx.is_diagnostic_item(sym::default_fn, id))
                && let ty::FnDef(_, args) = cx.typeck_results().expr_ty(expr).kind()
                && let Some(adt) = args.type_at(0).ty_adt_def()
                && Some(adt.did()) == self.random_state
            {
                Some((Input::Entropy, "std::hash::RandomState::default"))
            } else if writes_through_lock_guard(cx, expr) {
                Some((Input::DebugMutation, "a write through a lock guard"))
            } else {
                None
            }
        });
        if let Some((input, path)) = input {
            let lint = match input {
                Input::DebugMutation if in_debug_formatter(cx, expr) => SV_CORE_DEBUG_MUTATION,
                Input::DebugMutation => return,
                _ => SV_CORE_HOST_INPUT,
            };
            span_lint_and_help(cx, lint, expr.span, format!("Core uses {path}"), None, input.help());
        }

        self.hash_order.check(cx, expr);
    }
}

fn writes_through_lock_guard(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    let mut place = match expr.kind {
        ExprKind::Assign(place, ..) | ExprKind::AssignOp(_, place, _) => place,
        _ => return false,
    };
    loop {
        place = match place.kind {
            ExprKind::Unary(UnOp::Deref, base) | ExprKind::Field(base, _) | ExprKind::Index(base, ..) => base,
            _ => return false,
        };
        if let Some(adt) = cx.typeck_results().expr_ty(place).peel_refs().ty_adt_def()
            && matches!(cx.tcx.get_diagnostic_name(adt.did()), Some(sym::MutexGuard | sym::RwLockWriteGuard))
        {
            return true;
        }
    }
}

fn in_debug_formatter(cx: &LateContext<'_>, expr: &Expr<'_>) -> bool {
    cx.tcx.hir_parent_iter(expr.hir_id).any(|(_, node)| {
        matches!(node, Node::Expr(closure) if matches!(closure.kind, ExprKind::Closure(..))
        && macro_backtrace(closure.span).any(|call| {
            cx.tcx.crate_name(call.def_id.krate).as_str() == "statevec_api"
                && cx.tcx.item_name(call.def_id).as_str() == "sv_debug"
        }))
    })
}
