//! Property reads by an already-interned key id (ADR-0541): the plan-token
//! counterparts of `node_prop_at` / `rel_prop_at`. A sibling of `mod.rs`.

use super::*;
use relate_names::PropKeyId;

impl Graph {
    /// [`Self::node_prop_at`] with the key already interned.
    pub(crate) fn node_prop_id_at(&self, id: NodeId, ts: u64, kid: PropKeyId) -> Option<Value> {
        PropStore::point(self, ts, id, kid)
    }

    /// [`Self::rel_prop_at`] with the key already interned.
    pub(crate) fn rel_prop_id_at(&self, id: RelId, ts: u64, kid: PropKeyId) -> Option<Value> {
        self.rels.get(&id).and_then(|vers| {
            visible_version(&vers, ts).and_then(|v| v.live.props.view().get_owned(kid))
        })
    }
}
