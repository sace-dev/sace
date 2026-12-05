use super::{CommitEngine, CommitError, TxId};
use crate::adapter::LanguageAdapter;
use crate::store::ObjectStore;
use sace_model::{Contract, Diagnostic, SymbolId, SymbolVersion};
use std::collections::BTreeMap;

/// Where `create_symbol` puts a new symbol in its container's projection order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SymbolPlacement {
    /// Append after every live member (the default).
    #[default]
    End,
    /// Immediately before this live member of the target container.
    Before(SymbolId),
    /// Immediately after this live member of the target container.
    After(SymbolId),
}

impl SymbolPlacement {
    /// Placement from the optional `before_symbol_id` / `after_symbol_id` tool parameters.
    ///
    /// # Errors
    /// [`CommitError::InvalidPlacement`] when both anchors are set.
    pub fn from_anchors(before: Option<&str>, after: Option<&str>) -> Result<Self, CommitError> {
        match (before, after) {
            (Some(b), Some(a)) => Err(CommitError::InvalidPlacement(format!(
                "set at most one of before_symbol_id (`{b}`) and after_symbol_id (`{a}`)"
            ))),
            (Some(b), None) => Ok(Self::Before(b.to_string())),
            (None, Some(a)) => Ok(Self::After(a.to_string())),
            (None, None) => Ok(Self::End),
        }
    }
}

/// `order_rank` of a symbol placed next to `anchor` (a live member of `container_id`) plus the
/// re-ranked siblings that must follow it, given the container's live `members` at
/// `tx.base + staged`.
///
/// Members are taken in projection order `(order_rank, symbol_id)`. The new rank is
/// `anchor + 1` after the anchor, and `max(predecessor + 1, anchor)` before it; then each
/// following member is bumped to `previous + 1` only while it would not sort after its
/// predecessor. Ranks only ever grow by small `+ 1` steps from an existing rank, so the high bits
/// an adapter packs into `order_rank` (the Rust adapter's import-slot / trailing-import counts)
/// are inherited from the anchor and never disturbed, and members before the slot keep theirs.
/// Each bumped sibling is a clone of its staged-or-base version with only `order_rank` changed.
///
/// # Errors
/// [`CommitError::InvalidPlacement`] when `anchor` is not a live member of `container_id`.
pub fn placement_ranks(
    members: &BTreeMap<SymbolId, SymbolVersion>,
    container_id: &str,
    anchor: &str,
    after: bool,
) -> Result<(u64, Vec<SymbolVersion>), CommitError> {
    placement_ranks_with_candidate(members, container_id, anchor, after, None)
}

fn placement_ranks_with_candidate(
    members: &BTreeMap<SymbolId, SymbolVersion>,
    container_id: &str,
    anchor: &str,
    after: bool,
    candidate: Option<u64>,
) -> Result<(u64, Vec<SymbolVersion>), CommitError> {
    let mut order: Vec<&SymbolVersion> = members.values().collect();
    order.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    let Some(pos) = order.iter().position(|sv| sv.symbol_id == anchor) else {
        return Err(CommitError::InvalidPlacement(format!(
            "anchor `{anchor}` is not a live symbol of container `{container_id}`"
        )));
    };
    let slot = pos + usize::from(after);
    let predecessor = slot.checked_sub(1).and_then(|i| order.get(i));
    if let Some(rank) = candidate
        && predecessor.is_none_or(|sv| sv.order_rank < rank)
        && order.get(slot).is_none_or(|sv| rank < sv.order_rank)
    {
        return Ok((rank, Vec::new()));
    }
    let anchor_rank = members.get(anchor).map_or(0, |sv| sv.order_rank);
    let (rank, first_follower) = if after {
        (anchor_rank.saturating_add(1), pos + 1)
    } else {
        let floor = pos
            .checked_sub(1)
            .and_then(|i| order.get(i))
            .map_or(anchor_rank, |p| p.order_rank.saturating_add(1));
        (floor.max(anchor_rank), pos)
    };
    let mut previous = rank;
    let mut bumped = Vec::new();
    for sv in order.iter().skip(first_follower) {
        if sv.order_rank > previous {
            break;
        }
        let mut next = (*sv).clone();
        next.order_rank = previous.saturating_add(1);
        next.rehash();
        previous = next.order_rank;
        bumped.push(next);
    }
    Ok((rank, bumped))
}

impl CommitEngine {
    /// [`Self::stage_create_symbol`] at an explicit [`SymbolPlacement`].
    ///
    /// `End` is exactly [`Self::stage_create_symbol`] (the caller's `order_rank`, usually
    /// [`Self::next_order_rank`], is kept). `Before` / `After` require the anchor to be a live
    /// member of the target container at `tx.base + staged`; the new symbol's `order_rank` and the
    /// re-ranked followers come from [`placement_ranks`], the followers are staged as rank-only
    /// writes (refs, contract and contract overrides untouched) and the container is marked
    /// order-touched. All-or-nothing: on any error the tx's staged writes and order-touched set
    /// are restored, so no stray re-rank survives a rejected create.
    ///
    /// # Errors
    /// Every error of [`Self::stage_create_symbol`], plus `ContainerNotFound` for a dead target
    /// container and `InvalidPlacement` for an anchor that is not a live member of it.
    pub fn stage_create_symbol_placed(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        symbol: SymbolVersion,
        contract_override: Option<Contract>,
        placement: &SymbolPlacement,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        self.stage_create_symbol_with_order(
            store,
            adapter,
            tx_id,
            symbol,
            contract_override,
            (placement, None),
        )
    }

    /// Use the imported rank for the new symbol when it fits strictly between its neighbors.
    /// Otherwise use the ordinary placement plan, including any bumps it requires.
    ///
    /// # Errors
    /// See [`Self::stage_create_symbol_placed`].
    pub fn stage_create_symbol_with_order(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        mut symbol: SymbolVersion,
        contract_override: Option<Contract>,
        order: (&SymbolPlacement, Option<u64>),
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let (placement, canonical) = order;
        let (anchor, after) = match placement {
            SymbolPlacement::End => {
                return self.stage_create_symbol(store, adapter, tx_id, symbol, contract_override);
            }
            SymbolPlacement::Before(a) => (a.as_str(), false),
            SymbolPlacement::After(a) => (a.as_str(), true),
        };
        let tx = self.tx(tx_id)?;
        let cid = symbol.container_id.clone();
        if Self::staged_container(store, tx, &cid)?.is_none() {
            return Err(CommitError::ContainerNotFound(cid));
        }
        let members = Self::staged_live_members(store, tx, &cid)?;
        let (rank, bumped) =
            placement_ranks_with_candidate(&members, &cid, anchor, after, canonical)?;
        let extra = bumped
            .iter()
            .filter(|sv| !tx.writes.contains_key(&sv.symbol_id))
            .count()
            + usize::from(!tx.writes.contains_key(&symbol.symbol_id));
        self.check_stage_limit(tx, extra)?;
        let saved_writes = tx.writes.clone();
        let saved_order = tx.order_touched.clone();
        {
            let tx = self
                .txs
                .get_mut(&tx_id)
                .ok_or(CommitError::TxNotFound(tx_id))?;
            for sv in bumped {
                tx.writes.insert(sv.symbol_id.clone(), sv);
            }
            tx.order_touched.insert(cid);
        }
        symbol.order_rank = rank;
        let res = self.stage_create_symbol(store, adapter, tx_id, symbol, contract_override);
        if res.is_err()
            && let Some(tx) = self.txs.get_mut(&tx_id)
        {
            tx.writes = saved_writes;
            tx.order_touched = saved_order;
        }
        res
    }
}
