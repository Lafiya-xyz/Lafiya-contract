#![feature(rustc_private)]
#![warn(unused_extern_crates)]

extern crate rustc_hir;
extern crate rustc_lint;
extern crate rustc_middle;
extern crate rustc_session;
extern crate rustc_span;

use clippy_utils::diagnostics::span_lint;
use rustc_hir::intravisit::{walk_expr, FnKind, Visitor};
use rustc_hir::{BinOpKind, Body, Expr, ExprKind, FnDecl, ItemKind, Node};
use rustc_lint::{LateContext, LateLintPass};
use rustc_middle::ty::TyKind;
use rustc_span::{def_id::LocalDefId, Span, Symbol};

dylint_linting::dylint_library!();

#[unsafe(no_mangle)]
pub fn register_lints(sess: &rustc_session::Session, store: &mut rustc_lint::LintStore) {
    dylint_linting::init_config(sess);
    store.register_lints(&[
        PERSISTENT_SET_WITHOUT_TTL,
        STORAGE_IN_LOOP,
        UNCHECKED_AMOUNT_ARITHMETIC,
        UNLIMITED_BUDGET_IN_TESTS,
        NARROWING_AMOUNT_CAST,
        INSTANCE_STORAGE_USER_KEY,
        STORAGE_WRITE_WITHOUT_AUTH,
    ]);
    store.register_late_lint_pass(Box::new(|_| Box::new(LafiyaLints)));
}

rustc_session::declare_lint! {
    /// Persistent `set` with no `extend_ttl` in the same function.
    pub PERSISTENT_SET_WITHOUT_TTL, Warn, "persistent storage write without a nearby extend_ttl"
}
rustc_session::declare_lint! {
    /// Storage access inside a loop.
    pub STORAGE_IN_LOOP, Warn, "storage access inside a loop"
}
rustc_session::declare_lint! {
    /// `+ - *` on an i128/u128 amount.
    pub UNCHECKED_AMOUNT_ARITHMETIC, Warn, "unchecked arithmetic on an amount type"
}
rustc_session::declare_lint! {
    /// `reset_unlimited()` outside an allowlisted file (benchmarks).
    pub UNLIMITED_BUDGET_IN_TESTS, Warn, "unlimited budget outside an allowlisted benchmark file"
}
rustc_session::declare_lint! {
    /// Narrowing `as` cast from an i128/u128 amount to a smaller integer type.
    pub NARROWING_AMOUNT_CAST, Warn, "narrowing cast on an amount type; use try_into() and handle the error"
}
rustc_session::declare_lint! {
    /// `instance()` storage write keyed by a user-controlled `DataKey` variant.
    pub INSTANCE_STORAGE_USER_KEY, Warn, "instance storage keyed by user-controlled data; use persistent storage"
}
rustc_session::declare_lint! {
    /// `pub fn` in a `#[contractimpl]` block that mutates storage without an auth check.
    pub STORAGE_WRITE_WITHOUT_AUTH, Warn, "storage write without require_auth or a role check"
}
rustc_session::declare_lint_pass!(LafiyaLints => [
    PERSISTENT_SET_WITHOUT_TTL,
    STORAGE_IN_LOOP,
    UNCHECKED_AMOUNT_ARITHMETIC,
    UNLIMITED_BUDGET_IN_TESTS,
    NARROWING_AMOUNT_CAST,
    INSTANCE_STORAGE_USER_KEY,
    STORAGE_WRITE_WITHOUT_AUTH
]);

/// Files allowed to disable the budget (benchmarks). Matched as a path suffix.
const UNLIMITED_BUDGET_ALLOWLIST: &[&str] = &["benches/", "/benchmarks/", "benches.rs"];

/// `DataKey` variants that are fixed singletons and safe to keep in instance storage.
const INSTANCE_SINGLETON_KEYS: &[&str] = &["Admin", "Paused", "Initialized", "Config", "Version"];

/// Methods that mutate storage.
const STORAGE_WRITE_METHODS: &[&str] = &["set", "remove", "update", "push_back", "pop_front", "extend_ttl"];

/// Methods that perform an authorization check.
const AUTH_METHODS: &[&str] = &["require_auth", "require_auth_for_args"];

/// Helpers that perform a role check (e.g. `require_admin`, `assert_owner`).
fn is_role_check_name(name: &str) -> bool {
    name.starts_with("require_") || name.starts_with("assert_") || name.ends_with("_auth")
}

/// True when the type is a user-controlled payload type (Address, BytesN, u64, ...).
fn is_user_controlled_ty(ty: &rustc_middle::ty::Ty<'_>) -> bool {
    match ty.kind() {
        TyKind::Adt(adt, _) => {
            let name = adt.did().name.as_str();
            matches!(name, "Address" | "BytesN" | "Bytes" | "String" | "Symbol")
        }
        TyKind::Uint(_) | TyKind::Int(_) => true,
        _ => false,
    }
}

/// If `e` is a `DataKey::Variant(..)` path expression, return the variant name and
/// whether it carries a user-controlled payload.
fn data_key_variant<'a>(cx: &LateContext<'_>, e: &'a Expr<'_>) -> Option<(&'a str, bool)> {
    let ExprKind::Call(callee, args) = e.kind else { return None };
    let ExprKind::Path(qpath) = &callee.kind else { return None };
    let rustc_hir::QPath::Resolved(_, path) = qpath else { return None };
    let segs: Vec<_> = path.segments.iter().collect();
    let variant = segs.last()?.ident.name.as_str();
    let parent = segs.len().checked_sub(2).map(|i| segs[i].ident.name.as_str());
    if parent != Some("DataKey") {
        return None;
    }
    let has_user_payload = args.iter().any(|arg| is_user_controlled_ty(&cx.typeck_results().expr_ty(arg)));
    Some((variant, has_user_payload))
}

fn is_budget_allowlisted(span: Span) -> bool {
    let path = span.source_callsite().get_filename();
    UNLIMITED_BUDGET_ALLOWLIST.iter().any(|allowed| path.contains(allowed))
}

/// `x.storage().persistent().set(..)` etc: returns the storage kind and method.
fn storage_call<'a>(e: &'a Expr<'_>) -> Option<(&'a str, &'a str)> {
    let ExprKind::MethodCall(seg, recv, _, _) = e.kind else { return None };
    let ExprKind::MethodCall(kind, inner, _, _) = recv.kind else { return None };
    let ExprKind::MethodCall(storage, _, _, _) = inner.kind else { return None };
    if storage.ident.name.as_str() != "storage" {
        return None;
    }
    Some((kind.ident.name.as_str(), seg.ident.name.as_str()))
}

struct Scan<'a, 'tcx> {
    cx: &'a LateContext<'tcx>,
    loop_depth: u32,
    persistent_sets: Vec<Span>,
    has_extend_ttl: bool,
    has_auth_check: bool,
    storage_writes: Vec<Span>,
}

impl<'tcx> Visitor<'tcx> for Scan<'_, 'tcx> {
    fn visit_expr(&mut self, e: &'tcx Expr<'tcx>) {
        if let Some((kind, method)) = storage_call(e) {
            if self.loop_depth > 0 {
                span_lint(self.cx, STORAGE_IN_LOOP, e.span, "storage access inside a loop; hoist or batch it");
            }
            if kind == "persistent" && method == "set" {
                self.persistent_sets.push(e.span);
            }
            if method == "extend_ttl" {
                self.has_extend_ttl = true;
            }
            if kind == "instance" && matches!(method, "set" | "remove") {
                if let ExprKind::MethodCall(_, _, args, _) = e.kind {
                    if let Some(key) = args.first() {
                        if let Some((variant, user_payload)) = data_key_variant(self.cx, key) {
                            if user_payload && !INSTANCE_SINGLETON_KEYS.contains(&variant) {
                                span_lint(
                                    self.cx,
                                    INSTANCE_STORAGE_USER_KEY,
                                    key.span,
                                    "instance storage keyed by user-controlled data; use persistent storage",
                                );
                            }
                        }
                    }
                }
            }
            if STORAGE_WRITE_METHODS.contains(&method) {
                self.storage_writes.push(e.span);
            }
        }
        if let ExprKind::Cast(inner, _) = e.kind {
            let src = self.cx.typeck_results().expr_ty(inner);
            let dst = self.cx.typeck_results().expr_ty(e);
            let src_is_amount = matches!(
                src.kind(),
                TyKind::Int(rustc_middle::ty::IntTy::I128) | TyKind::Uint(rustc_middle::ty::UintTy::U128)
            );
            let dst_is_narrower_int = matches!(dst.kind(), TyKind::Int(_) | TyKind::Uint(_))
                && !matches!(
                    dst.kind(),
                    TyKind::Int(rustc_middle::ty::IntTy::I128) | TyKind::Uint(rustc_middle::ty::UintTy::U128)
                );
            if src_is_amount && dst_is_narrower_int {
                span_lint(
                    self.cx,
                    NARROWING_AMOUNT_CAST,
                    e.span,
                    "narrowing cast on an amount type; use try_into() and handle the error",
                );
            }
        }
        if let ExprKind::Binary(op, l, _) = e.kind {
            if matches!(op.node, BinOpKind::Add | BinOpKind::Sub | BinOpKind::Mul)
                && matches!(self.cx.typeck_results().expr_ty(l).kind(), TyKind::Int(rustc_middle::ty::IntTy::I128) | TyKind::Uint(rustc_middle::ty::UintTy::U128))
            {
                span_lint(self.cx, UNCHECKED_AMOUNT_ARITHMETIC, e.span, "use checked_add/checked_sub/checked_mul on amounts");
            }
        }
        if let ExprKind::MethodCall(seg, _, _, _) = e.kind {
            let name = seg.ident.name.as_str();
            if name == "reset_unlimited" && !is_budget_allowlisted(e.span) {
                span_lint(
                    self.cx,
                    UNLIMITED_BUDGET_IN_TESTS,
                    e.span,
                    "reset_unlimited() outside an allowlisted benchmark file; use network-realistic budgets",
                );
            }
            if AUTH_METHODS.contains(&name) || is_role_check_name(name) {
                self.has_auth_check = true;
            }
        }
        if matches!(e.kind, ExprKind::Loop(..)) {
            self.loop_depth += 1;
            walk_expr(self, e);
            self.loop_depth -= 1;
        } else {
            walk_expr(self, e);
        }
    }
}

impl<'tcx> LateLintPass<'tcx> for LafiyaLints {
    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx rustc_hir::Item<'tcx>) {
        if is_common_crate(cx) {
            return;
        }
        // Only flag items defined at the crate root of a contract, not imports/uses.
        if !matches!(item.kind, ItemKind::Fn { .. } | ItemKind::Const(..) | ItemKind::Static(..)) {
            return;
        }
        if is_governance_name(item.ident.name) {
            span_lint(
                cx,
                GOVERNANCE_PRIMITIVE_REDEFINED,
                item.span,
                "governance primitive redefined locally; use lafiya-contract-common",
            );
        }
    }

    fn check_fn(&mut self, cx: &LateContext<'tcx>, kind: FnKind<'tcx>, _: &'tcx FnDecl<'tcx>, body: &'tcx Body<'tcx>, _: Span, _: LocalDefId) {
        let mut scan = Scan {
            cx,
            loop_depth: 0,
            persistent_sets: vec![],
            has_extend_ttl: false,
            has_auth_check: false,
            storage_writes: vec![],
        };
        scan.visit_expr(body.value);
        if !scan.has_extend_ttl {
            for span in scan.persistent_sets {
                span_lint(cx, PERSISTENT_SET_WITHOUT_TTL, span, "persistent set without extend_ttl in the same function");
            }
        }
        if !scan.has_auth_check {
            let is_pub_contract_fn = matches!(kind, FnKind::ItemFn(_, _, header) if header.is_pub())
                && is_in_contractimpl(cx);
            if is_pub_contract_fn {
                for span in scan.storage_writes {
                    span_lint(
                        cx,
                        STORAGE_WRITE_WITHOUT_AUTH,
                        span,
                        "storage write without require_auth or a role check",
                    );
                }
            }
        }
    }

    fn check_item(&mut self, cx: &LateContext<'tcx>, item: &'tcx rustc_hir::Item<'tcx>) {
        let rustc_hir::ItemKind::Const(ident, _, body_id) = item.kind else { return };
        let body = cx.tcx.hir_body(body_id);
        let ExprKind::Lit(lit) = body.value.kind else { return };
        let rustc_hir::LitKind::Int(value, _) = lit.node else { return };
        let ty = cx.typeck_results().expr_ty(&body.value);
        let is_raw_time_int = matches!(
            ty.kind(),
            TyKind::Uint(rustc_middle::ty::UintTy::U32) | TyKind::Uint(rustc_middle::ty::UintTy::U64)
        );
        if !is_raw_time_int {
            return;
        }
        let name = ident.name.as_str();
        if name_looks_like_time(&name) || value_looks_like_time(value.get()) {
            span_lint(
                cx,
                RAW_TIME_CONSTANT,
                item.span,
                "raw integer time constant; use `lafiya_contract_common::time::Seconds` or `Ledgers`",
            );
        }
    }
}

#[test]
fn ui() {
    dylint_testing::ui_test(env!("CARGO_PKG_NAME"), "ui");
}
