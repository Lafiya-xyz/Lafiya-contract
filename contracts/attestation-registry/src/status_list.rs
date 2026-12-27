//! Status-list segments and the Merkle root that commits to them
//! (docs/specs/status-list-integrity.md).

use crate::{
    admin, DataKey, Error, StatusListRoot, StatusListSegment, StatusListSegmentPublished,
    INSTANCE_BUMP_AMOUNT, INSTANCE_LIFETIME_THRESHOLD, MAX_STATUS_LIST_SEGMENTS,
};
use soroban_sdk::{Bytes, BytesN, Env, Vec};

/// Prefix of inner Merkle nodes. Leaf preimages start with a big-endian
/// segment index below `MAX_STATUS_LIST_SEGMENTS`, so their first byte is
/// always `0x00` and a node can never be passed off as a leaf.
const NODE_PREFIX: u8 = 0x01;

/// See [`crate::AttestationRegistry::publish_status_list_segment`].
pub(crate) fn publish_status_list_segment(
    env: Env,
    index: u32,
    version: u32,
    commitment: BytesN<32>,
) -> Result<(), Error> {
    admin::admin(&env)?.require_auth();
    // Indices are contiguous from zero so the root covers every segment.
    if index >= MAX_STATUS_LIST_SEGMENTS || (index > 0 && segment(&env, index - 1).is_none()) {
        return Err(Error::InvalidStatusListSegment);
    }
    if segment(&env, index).is_some_and(|existing| version <= existing.version) {
        return Err(Error::InvalidStatusListSegment);
    }
    let key = DataKey::StatusListSegment(index);
    let segment = StatusListSegment {
        index,
        version,
        commitment: commitment.clone(),
    };
    env.storage().persistent().set(&key, &segment);
    env.storage()
        .persistent()
        .extend_ttl(&key, INSTANCE_LIFETIME_THRESHOLD, INSTANCE_BUMP_AMOUNT);
    StatusListSegmentPublished {
        index,
        version,
        commitment,
    }
    .publish(&env);
    Ok(())
}

/// See [`crate::AttestationRegistry::get_status_list_segment`].
pub(crate) fn get_status_list_segment(env: Env, index: u32) -> Option<StatusListSegment> {
    segment(&env, index)
}

/// See [`crate::AttestationRegistry::set_status_list_root`].
pub(crate) fn set_status_list_root(env: Env, version: u32, root: BytesN<32>) -> Result<(), Error> {
    admin::admin(&env)?.require_auth();
    if get_status_list_root(env.clone()).is_some_and(|current| version <= current.version) {
        return Err(Error::InvalidStatusListSegment);
    }
    if computed_root(&env).as_ref() != Some(&root) {
        return Err(Error::StatusListRootMismatch);
    }
    env.storage()
        .instance()
        .set(&DataKey::StatusListRoot, &StatusListRoot { version, root });
    Ok(())
}

/// See [`crate::AttestationRegistry::get_status_list_root`].
pub(crate) fn get_status_list_root(env: Env) -> Option<StatusListRoot> {
    env.storage().instance().get(&DataKey::StatusListRoot)
}

fn segment(env: &Env, index: u32) -> Option<StatusListSegment> {
    env.storage()
        .persistent()
        .get(&DataKey::StatusListSegment(index))
}

/// Merkle root over the commitments of all published segments, in index
/// order. An unpaired node moves up a level unchanged. `None` when no segment
/// is published.
fn computed_root(env: &Env) -> Option<BytesN<32>> {
    let mut level: Vec<BytesN<32>> = Vec::new(env);
    // loop-bound: MAX_STATUS_LIST_SEGMENTS -- <=32 persistent reads
    for index in 0..MAX_STATUS_LIST_SEGMENTS {
        let Some(segment) = segment(env, index) else {
            break;
        };
        level.push_back(segment.commitment);
    }
    while level.len() > 1 {
        let mut next = Vec::new(env);
        let mut i = 0;
        while let Some(left) = level.get(i) {
            next.push_back(match level.get(i + 1) {
                Some(right) => {
                    let mut node = Bytes::from_array(env, &[NODE_PREFIX]);
                    node.append(&left.into());
                    node.append(&right.into());
                    env.crypto().sha256(&node).to_bytes()
                }
                None => left,
            });
            i += 2;
        }
        level = next;
    }
    level.first()
}
