//! Moved-file lineage for the micro-spillover guardrail: relocating an existing file (a
//! `move_containers` rename mints a new container id and deletes the old one) is not a new
//! cap-dodging spillover.

use sace_model::Snapshot;

/// Whether `container_id`, absent from `before`, is an existing file relocated by a move: it has
/// live members, and every one of them was live in `before` in a container that no longer exists
/// in `after`. Moving symbols out of a container that still exists (for example out of the
/// near-cap sibling) is NOT a relocation, so such a tiny new file is still a spillover.
pub(super) fn is_relocated_container(
    before: &Snapshot,
    after: &Snapshot,
    container_id: &str,
) -> bool {
    let mut members = after
        .live_symbols()
        .filter(|(_, symbol)| symbol.container_id == container_id)
        .peekable();
    if members.peek().is_none() {
        return false;
    }
    members.all(|(symbol_id, _)| {
        before.symbols.get(symbol_id).is_some_and(|old| {
            old.alive
                && old.container_id != container_id
                && before.containers.contains_key(&old.container_id)
                && !after.containers.contains_key(&old.container_id)
        })
    })
}
