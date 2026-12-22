//! The two-sided comparison-orientation policy shared by the planner
//! and the executor, plus the filtered property-access recognizers
//! derived from the base shape: `key_of` and `var_key_side`, the
//! side-selection core, and the op-mirror policy stacked on it. The
//! pure `<var>.<key>` shape recognizers (`var_prop`, `var_prop_owned`)
//! live in `ast` beside the `Expr` type they recognize; the dependency
//! points one way, from this module into `ast`.

use crate::ast::{is_pred_op, var_prop, BinaryOp, UnaryOp};
use crate::Expr;
use relate_names::SmallName;

/// The side-selection core with the from-left mode flag `orient` needs;
/// the public `orient_side` maps it down.
fn side_core<'a, K, R>(
    recognizer: R,
    left: &'a Expr,
    right: &'a Expr,
) -> Option<(K, &'a Expr, bool)>
where
    R: Fn(&'a Expr) -> Option<K>,
{
    if let Some(k) = recognizer(left) {
        return Some((k, right, true));
    }
    recognizer(right).map(|k| (k, left, false))
}

/// The two-sided side-selection core: what the `recognizer` matched, and
/// the other side. Op-free two-sided sites call this directly; the
/// op-carrying policy on top of it is `orient` below.
pub fn orient_side<'a, K, R>(
    recognizer: R,
    left: &'a Expr,
    right: &'a Expr,
) -> Option<(K, &'a Expr)>
where
    R: Fn(&'a Expr) -> Option<K>,
{
    side_core(recognizer, left, right).map(|(k, other, _)| (k, other))
}

/// The var's own property key, two-sided: whichever operand carries
/// `var` contributes its key, and the other operand comes back. The
/// `orient_side` composition over
/// `key_of` — a named fn because a closure cannot tie the borrowed
/// key's lifetime to the core's generic input.
pub fn var_key_side<'a>(
    var: &SmallName,
    left: &'a Expr,
    right: &'a Expr,
) -> Option<(&'a SmallName, &'a Expr)> {
    orient_side(|e| key_of(e, var), left, right)
}

/// The var's own property key — `var_prop` filtered to `var`. The var
/// side compares by text (`SmallName`'s `&str` equality); the key rides
/// the IR's own name representation.
pub fn key_of<'e>(expr: &'e Expr, var: &SmallName) -> Option<&'e SmallName> {
    var_prop(expr)
        .filter(|(name, _)| name == &var)
        .map(|(_, key)| key)
}

/// Whether `keys` name a complete composite key: two or more distinct
/// properties. The one admission rule the executor's keyed seek and the
/// plan narration's composite candidate both read, so neither re-spells
/// the threshold or the distinctness test.
pub fn is_complete_key<S: AsRef<str>>(keys: &[S]) -> bool {
    keys.len() >= 2
        && keys
            .iter()
            .enumerate()
            .all(|(at, key)| keys[..at].iter().all(|seen| seen.as_ref() != key.as_ref()))
}

/// `Some(op)` means "the comparison mirrored for swapped operands". `In`
/// is not operand-symmetric (`a IN b` != `b IN a`), so it mirrors to
/// nothing — a recognized operand on the right of an `IN` declines the
/// recognition, like every other unservable shape.
pub fn flip_cmp(op: BinaryOp) -> Option<BinaryOp> {
    Some(match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Lte => BinaryOp::Gte,
        BinaryOp::Gte => BinaryOp::Lte,
        BinaryOp::Eq | BinaryOp::Neq => op,
        _ => return None,
    })
}

/// The two-sided orientation policy, stated once: the operand `recognizer`
/// matches on the left keeps the op; on the right the op mirrors via
/// [`flip_cmp`] — which also declines the operand-asymmetric ops (`In`
/// among them) — and an operand neither side recognizes declines the whole
/// recognition. The `Expr` in the result is the other side, in oriented
/// (left-hand) position.
pub fn orient<'a, K, R>(
    recognizer: R,
    left: &'a Expr,
    right: &'a Expr,
    op: BinaryOp,
) -> Option<(K, &'a Expr, BinaryOp)>
where
    R: Fn(&'a Expr) -> Option<K>,
{
    let (k, other, from_left) = side_core(recognizer, left, right)?;
    let op = if from_left { op } else { flip_cmp(op)? };
    Some((k, other, op))
}

/// How an expression spells a variable's identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityForm {
    /// The bare variable.
    Entity,
    /// `id(var)`.
    Id,
    /// `elementId(var)`.
    ElementId,
}

/// The identity form of `expr` when it spells `var`'s identity.
pub fn identity_form(expr: &Expr, var: &SmallName) -> Option<IdentityForm> {
    match expr {
        Expr::Variable(v) => (v == var).then_some(IdentityForm::Entity),
        Expr::Function { name, args, .. } => {
            let [Expr::Variable(v)] = args.as_slice() else {
                return None;
            };
            if v != var {
                return None;
            }
            name.with_str(|text| {
                if text.eq_ignore_ascii_case("id") {
                    Some(IdentityForm::Id)
                } else if text.eq_ignore_ascii_case("elementid") {
                    Some(IdentityForm::ElementId)
                } else {
                    None
                }
            })
        }
        _ => None,
    }
}

/// A conjunct that names `var` by identity: the form, the other
/// operand, and `=` or `IN`. An equality reads from either side; `IN` only
/// from its left ([`orient`] declines the mirror).
pub fn identity_comparison<'a>(
    expr: &'a Expr,
    var: &SmallName,
) -> Option<(IdentityForm, &'a Expr, BinaryOp)> {
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    if !matches!(op, BinaryOp::Eq | BinaryOp::In) {
        return None;
    }
    orient(|side| identity_form(side, var), left, right, *op)
}

/// Whether `expr` is exactly the property read `var.key`.
pub fn is_key(expr: &Expr, var: &SmallName, key: &SmallName) -> bool {
    var_prop(expr).is_some_and(|(v, k)| v == var && k == key)
}

/// Whether `conjunct` is exactly `var.key IS NOT NULL` — the bare guard,
/// the one shape of [`rejects_null_property`] that keeps every non-null
/// value of the key and nothing else.
pub fn is_not_null_guard(conjunct: &Expr, var: &SmallName, key: &SmallName) -> bool {
    matches!(
        conjunct,
        Expr::Unary { op: UnaryOp::IsNotNull, expr } if is_key(expr, var, key)
    )
}

/// Whether `conjunct` is `false` or `null` whenever `var.key` is null, with
/// `var.key` a bare operand: a predicate (`=`, `<>`, `<`, `<=`, `>`, `>=`,
/// `IN`, `STARTS WITH`, `ENDS WITH`, `CONTAINS`, `=~` — [`is_pred_op`], the
/// one table) or `IS NOT NULL` over it, a `NOT` over a bare comparison of it
/// (not `IN`: `null IN []` is `false`), an `AND` with such a side, or an
/// `OR` whose every arm is such. A `WHERE` keeps only rows its conjuncts
/// answer true, so a conjunct that rejects a null property leaves the key
/// known non-null. A function or expression over the key
/// (`coalesce(n.p, 0) > 1`, `n.p + 0`), `IS NULL`, a `NOT` over anything
/// but a bare comparison, and an `OR` arm that does not constrain the key
/// do not count — the one policy the
/// planner's narration and the executor's ordered index scan share.
pub fn rejects_null_property(conjunct: &Expr, var: &SmallName, key: &SmallName) -> bool {
    let names_key = |expr: &Expr| is_key(expr, var, key);
    match conjunct {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => rejects_null_property(left, var, key) || rejects_null_property(right, var, key),
        Expr::Binary {
            op: BinaryOp::Or,
            left,
            right,
        } => rejects_null_property(left, var, key) && rejects_null_property(right, var, key),
        Expr::Binary { op, left, right } if is_pred_op(*op) => names_key(left) || names_key(right),
        // `NOT` of a bare comparison: a null operand makes the comparison
        // null, and `NOT null` is null. (`IN` is left out: `null IN []` is
        // `false`, so its negation passes a null key. A negated `AND`/`OR`
        // is left out for the same reason — `false` negates to `true`.)
        Expr::Unary {
            op: UnaryOp::Not,
            expr,
        } => matches!(
            expr.as_ref(),
            Expr::Binary { op, left, right }
                if is_pred_op(*op) && *op != BinaryOp::In && (names_key(left) || names_key(right))
        ),
        // The one `IS NOT NULL` recognizer.
        _ => is_not_null_guard(conjunct, var, key),
    }
}

#[cfg(test)]
mod null_reject_tests {
    use super::*;

    fn prop(var: &str, key: &str) -> Expr {
        Expr::Property {
            expr: Box::new(Expr::Variable(SmallName::from_name(var))),
            key: SmallName::from_name(key),
            key_id: Default::default(),
        }
    }

    fn int(n: i64) -> Expr {
        Expr::Int(n)
    }

    fn bin(op: BinaryOp, left: Expr, right: Expr) -> Expr {
        Expr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    fn rejects(e: &Expr) -> bool {
        rejects_null_property(e, &SmallName::from_name("n"), &SmallName::from_name("p"))
    }

    #[test]
    fn every_predicate_operator_over_the_bare_key_rejects_null() {
        for op in [
            BinaryOp::Eq,
            BinaryOp::Neq,
            BinaryOp::Lt,
            BinaryOp::Gt,
            BinaryOp::Lte,
            BinaryOp::Gte,
            BinaryOp::In,
            BinaryOp::StartsWith,
            BinaryOp::EndsWith,
            BinaryOp::Contains,
            BinaryOp::Regex,
        ] {
            assert!(rejects(&bin(op, prop("n", "p"), int(1))), "{op:?}");
            assert!(rejects(&bin(op, int(1), prop("n", "p"))), "{op:?} mirrored");
        }
        let is_not_null = Expr::Unary {
            op: UnaryOp::IsNotNull,
            expr: Box::new(prop("n", "p")),
        };
        assert!(rejects(&is_not_null));
    }

    #[test]
    fn another_key_a_wrapped_key_and_is_null_do_not() {
        assert!(!rejects(&bin(BinaryOp::Eq, prop("n", "q"), int(1))));
        assert!(!rejects(&bin(BinaryOp::Eq, prop("m", "p"), int(1))));
        let wrapped = bin(
            BinaryOp::Gt,
            bin(BinaryOp::Add, prop("n", "p"), int(0)),
            int(1),
        );
        assert!(!rejects(&wrapped));
        let is_null = Expr::Unary {
            op: UnaryOp::IsNull,
            expr: Box::new(prop("n", "p")),
        };
        assert!(!rejects(&is_null));
    }

    fn not(expr: Expr) -> Expr {
        Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(expr),
        }
    }

    /// `NOT` keeps a bare comparison's null (`NOT null` is null) but not a
    /// compound or an `IN`: `false` negates to `true`, and `null IN []` is
    /// `false`.
    #[test]
    fn not_over_a_bare_comparison_rejects_null_and_over_anything_else_does_not() {
        assert!(rejects(&not(bin(BinaryOp::Lte, prop("n", "p"), int(1)))));
        assert!(rejects(&not(bin(
            BinaryOp::StartsWith,
            int(1),
            prop("n", "p")
        ))));
        assert!(!rejects(&not(bin(BinaryOp::In, prop("n", "p"), int(1)))));
        assert!(!rejects(&not(bin(BinaryOp::Eq, prop("n", "q"), int(1)))));
        let both = bin(
            BinaryOp::And,
            bin(BinaryOp::Gt, prop("n", "p"), int(1)),
            bin(BinaryOp::Gt, prop("n", "q"), int(1)),
        );
        assert!(!rejects(&not(both)));
        let is_null = Expr::Unary {
            op: UnaryOp::IsNull,
            expr: Box::new(prop("n", "p")),
        };
        assert!(!rejects(&not(is_null)));
    }

    #[test]
    fn and_needs_one_side_or_needs_every_arm() {
        let on_p = bin(BinaryOp::Gt, prop("n", "p"), int(1));
        let on_q = bin(BinaryOp::Eq, prop("n", "q"), int(3));
        assert!(rejects(&bin(BinaryOp::And, on_q.clone(), on_p.clone())));
        assert!(!rejects(&bin(BinaryOp::Or, on_q.clone(), on_p.clone())));
        let other_p = bin(BinaryOp::Eq, prop("n", "p"), int(7));
        assert!(rejects(&bin(BinaryOp::Or, on_p, other_p)));
        assert!(!rejects(&on_q));
    }
}
