use std::collections::{HashMap, HashSet};

use clippy_utils::diagnostics::span_lint_and_help;
use clippy_utils::higher::ForLoop;
use clippy_utils::paths::{PathNS, lookup_path_str};
use clippy_utils::res::MaybeDef;
use rustc_hir::{Expr, ExprKind};
use rustc_lint::LateContext;
use rustc_middle::ty::{self, Ty};
use rustc_span::def_id::DefId;
use rustc_span::sym;

use super::SV_CORE_UNORDERED_ITERATION;

const ORDERED_INPUT: &str = "use an ordered source, or sort by a key that resolves ties before this operation";
const SORTED_VEC: &str = "use an ordered source. If you collect without side effects and sort the vector by a total key before use, put expect(sv_core_unordered_iteration) on the collecting binding as shown in the SDK Core plugins guide";
const MAP_KEYS: &str = "choose the value for duplicate keys deterministically. If every destination key is unique, document why with a scoped expect(sv_core_unordered_iteration)";

#[derive(Clone, Copy)]
enum Operation {
    Traverse,
    Compare,
    Sum,
    Collect,
    Extend,
}

#[derive(Default)]
pub(super) struct HashOrder {
    sources: HashSet<DefId>,
    // Number of leading type parameters that supply iteration order. Closure, item,
    // and accumulator types can contain a HashMap without determining traversal order.
    adapters: HashMap<DefId, usize>,
    operations: HashMap<DefId, Operation>,
    collections: HashMap<DefId, &'static str>,
}

impl HashOrder {
    pub(super) fn resolve(&mut self, cx: &LateContext<'_>) {
        for (module, names) in [
            ("std::collections", &["HashMap", "HashSet"][..]),
            (
                "std::collections::hash_map",
                &["Iter", "IterMut", "IntoIter", "Keys", "Values", "ValuesMut", "IntoKeys", "IntoValues", "Drain"][..],
            ),
            (
                "std::collections::hash_set",
                &["Iter", "IntoIter", "Drain", "Difference", "Intersection", "SymmetricDifference", "Union"][..],
            ),
        ] {
            for name in names {
                self.sources
                    .extend(lookup_path_str(cx.tcx, PathNS::Type, &format!("{module}::{name}")));
            }
        }
        for (inputs, names) in [
            (
                1,
                &[
                    "Cloned",
                    "Copied",
                    "Cycle",
                    "Enumerate",
                    "Filter",
                    "FilterMap",
                    "Flatten",
                    "Fuse",
                    "Inspect",
                    "Map",
                    "MapWhile",
                    "Peekable",
                    "Rev",
                    "Scan",
                    "Skip",
                    "SkipWhile",
                    "StepBy",
                    "Take",
                    "TakeWhile",
                ][..],
            ),
            (2, &["Chain", "Zip", "FlatMap"][..]),
        ] {
            for name in names {
                for id in lookup_path_str(cx.tcx, PathNS::Type, &format!("std::iter::{name}")) {
                    self.adapters.insert(id, inputs);
                }
            }
        }
        for (operation, owner, methods) in [
            (
                Operation::Traverse,
                "core::iter::Iterator",
                &[
                    "next",
                    "nth",
                    "last",
                    "take",
                    "for_each",
                    "try_for_each",
                    "find",
                    "find_map",
                    "position",
                    "fold",
                    "try_fold",
                    "reduce",
                    "min_by",
                    "max_by",
                    "min_by_key",
                    "max_by_key",
                ][..],
            ),
            (Operation::Traverse, "core::iter::Peekable", &["peek"][..]),
            (Operation::Compare, "core::iter::Iterator", &["eq", "ne"][..]),
            (Operation::Sum, "core::iter::Iterator", &["sum"][..]),
            (Operation::Collect, "core::iter::Iterator", &["collect", "unzip", "partition"][..]),
            (Operation::Collect, "core::iter::FromIterator", &["from_iter"][..]),
            (Operation::Extend, "core::iter::Extend", &["extend"][..]),
        ] {
            for method in methods {
                for id in lookup_path_str(cx.tcx, PathNS::Value, &format!("{owner}::{method}")) {
                    self.operations.insert(id, operation);
                }
            }
        }
        for (name, help) in [
            ("std::vec::Vec", SORTED_VEC),
            ("std::collections::VecDeque", ORDERED_INPUT),
            ("std::collections::LinkedList", ORDERED_INPUT),
            ("std::string::String", ORDERED_INPUT),
            ("std::collections::BTreeMap", MAP_KEYS),
            ("std::collections::HashMap", MAP_KEYS),
        ] {
            for id in lookup_path_str(cx.tcx, PathNS::Type, name) {
                self.collections.insert(id, help);
            }
        }
    }

    fn hash_derived(&self, sequence: Ty<'_>) -> bool {
        let mut pending = vec![sequence];
        let mut visited = HashSet::new();
        while let Some(ty) = pending.pop() {
            if let ty::Adt(adt, args) = ty.peel_refs().kind() {
                if self.sources.contains(&adt.did()) {
                    return true;
                }
                if let Some(&inputs) = self.adapters.get(&adt.did())
                    && visited.insert(ty)
                {
                    pending.extend(args.types().take(inputs));
                }
            }
        }
        false
    }

    fn collection_help(&self, cx: &LateContext<'_>, destination: Ty<'_>) -> Option<&'static str> {
        match destination.peel_refs().kind() {
            // Collecting Result returns the first error, even if the successes form a set.
            ty::Adt(adt, _) if cx.tcx.is_diagnostic_item(sym::Result, adt.did()) => Some(ORDERED_INPUT),
            ty::Adt(adt, args) if cx.tcx.is_diagnostic_item(sym::Option, adt.did()) => {
                self.collection_help(cx, args.type_at(0))
            }
            ty::Adt(adt, args) if adt.is_box() && args.type_at(0).is_slice() => Some(ORDERED_INPUT),
            ty::Adt(adt, _) => self.collections.get(&adt.did()).copied(),
            ty::Tuple(fields) if fields.iter().any(|ty| self.collection_help(cx, ty).is_some()) => {
                Some(ORDERED_INPUT)
            }
            _ => None,
        }
    }

    fn iteration_source<'tcx>(
        &self,
        cx: &LateContext<'tcx>,
        expr: &'tcx Expr<'tcx>,
    ) -> Option<(&'tcx Expr<'tcx>, &'static str)> {
        let types = cx.typeck_results();
        let from_hash = |source: &'tcx Expr<'tcx>, help| {
            self.hash_derived(types.expr_ty(source)).then_some((source, help))
        };
        if let Some(for_loop) = ForLoop::hir(expr) {
            return from_hash(for_loop.arg, ORDERED_INPUT);
        }
        let (method, first, rest) = match expr.kind {
            ExprKind::MethodCall(_, receiver, args, ..) => (types.type_dependent_def_id(expr.hir_id)?, receiver, args),
            ExprKind::Call(callee, [first, rest @ ..])
                if expr.span.desugaring_kind().is_none()
                    && let ExprKind::Path(ref path) = callee.kind =>
            {
                (cx.qpath_res(path, callee.hir_id).opt_def_id()?, first, rest)
            }
            _ => return None,
        };
        match self.operations.get(&method)? {
            Operation::Traverse => from_hash(first, ORDERED_INPUT),
            Operation::Compare => from_hash(first, ORDERED_INPUT).or_else(|| from_hash(rest.first()?, ORDERED_INPUT)),
            Operation::Sum if matches!(types.expr_ty(expr).kind(), ty::Float(_)) => from_hash(first, ORDERED_INPUT),
            Operation::Collect => from_hash(first, self.collection_help(cx, types.expr_ty(expr))?),
            Operation::Extend => {
                let help = self.collection_help(cx, types.expr_ty_adjusted(first))?;
                from_hash(rest.first()?, help)
            }
            _ => None,
        }
    }

    pub(super) fn check<'tcx>(&self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if let Some((sequence, help)) = self.iteration_source(cx, expr) {
            span_lint_and_help(
                cx,
                SV_CORE_UNORDERED_ITERATION,
                sequence.span,
                "Core consumes hash collection iteration order",
                None,
                help,
            );
        }
    }
}
