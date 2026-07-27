//! §1.5 placement **recipes** — the layer-above's construction sequences for the
//! recurring lakearch shapes (type context §4, supersession §6.3, anchor §9.1,
//! graded membership §9.1/§9.3, materialized provenance §10.2). lakearch only
//! stores/traverses/matches (§1.1–§1.4); *composing* these shapes — appending the
//! frozen markers and the sub-contexts in the right order — is the §7.2 job of the
//! layer above.
//!
//! This module is the single home for every recipe the AI **Traverser**
//! (`ai::tools`) and the **Axiom Lab** (`scenario`) both build. A shape is defined
//! once here and reused, so the two callers can never drift into siblings that
//! encode the same §-recipe two slightly different ways (Reuse before Build /
//! Keine Redundanz). Each recipe returns the content ids a caller needs — the
//! shape's own id plus whatever sub-context an assertion or a follow-up append
//! must reference. The recipes are hatchery-specific §1.5 logic (they depend on
//! hatchery's own `vocab` type marker and on a passive kernel that decides
//! nothing), so they live locally, not in the kernel SDK.

use lakearch_core::{ContentId, Datum, Kernel as _, KernelError};

use crate::state::Kernel;
use crate::vocab;

/// §4 **type context**: `{hatchery-type-marker, type-leaf(name)}`. Type is not a
/// schema or a meta-type — only a context pointing at a type datum. Returns the
/// type-name leaf id and the context id.
pub fn type_context(k: &Kernel, name: &[u8]) -> Result<(ContentId, ContentId), KernelError> {
    let marker = k.append(&vocab::hatchery_type_marker())?;
    let type_leaf = k.append(&Datum::leaf(name.to_vec()))?;
    let ctx = Datum::node([marker, type_leaf]).ok_or(KernelError::Inconsistent)?;
    let ctx_id = k.append(&ctx)?;
    Ok((type_leaf, ctx_id))
}

/// §6.3 **supersession**: append the supersession marker and a `supersedes(older)`
/// context, then a newer node owning `extra_owns` plus that context. Nothing is
/// deleted (append-only) — the kernel never picks "the current" version (§6.4).
/// Returns the newer node id and the supersedes-context id.
pub fn supersede(
    k: &Kernel,
    older: ContentId,
    extra_owns: Vec<ContentId>,
) -> Result<(ContentId, ContentId), KernelError> {
    k.append(&Datum::supersession_marker())?;
    let sup_id = k.append(&Datum::supersedes(older))?;
    let mut owns = extra_owns;
    owns.push(sup_id);
    let newer = Datum::node(owns).ok_or(KernelError::Inconsistent)?;
    let newer_id = k.append(&newer)?;
    Ok((newer_id, sup_id))
}

/// §9.1 **anchor** (a class datum). Appends the anchor marker and the anchor over
/// `payload` (e.g. a name leaf). Other data reference the anchor, never a single
/// representative. Returns the anchor id.
pub fn anchor(k: &Kernel, payload: Vec<ContentId>) -> Result<ContentId, KernelError> {
    k.append(&Datum::anchor_marker())?;
    k.append(&Datum::anchor(payload))
}

/// §9.1/§9.3 graded **membership context** pointing a representative at `anchor`.
/// Appends the grade markers, the grade leaf, and the membership. The kernel never
/// reads the grade — it is opaque confidence for the layer above. Returns the
/// membership-context id (for the representative to own).
pub fn membership_context(
    k: &Kernel,
    anchor: ContentId,
    grade: &[u8],
) -> Result<ContentId, KernelError> {
    k.append(&Datum::membership_grade_marker())?;
    k.append(&Datum::membership_marker())?;
    let grade_value = k.append(&Datum::leaf(grade.to_vec()))?;
    k.append(&Datum::membership_grade(grade_value))?;
    k.append(&Datum::membership(anchor, grade_value))
}

/// §10.2 **materialized provenance**: append the origin marker and one
/// `origin(input)` per input, then materialize `computed_result(payload, inputs)`
/// (optionally superseding `replaces`). Re-computing lies outside; the store only
/// binds a result to its inputs so backward traversal finds dependents (§10.3).
/// Returns the result id and the optional supersession link.
pub fn materialize(
    k: &Kernel,
    payload: Vec<ContentId>,
    inputs: Vec<ContentId>,
    replaces: Option<ContentId>,
) -> Result<(ContentId, Option<ContentId>), KernelError> {
    k.append(&Datum::origin_marker())?;
    for inp in &inputs {
        k.append(&Datum::origin(*inp))?;
    }
    let result = Datum::computed_result(payload, inputs).ok_or(KernelError::Inconsistent)?;
    k.materialize(&result, replaces)
}
