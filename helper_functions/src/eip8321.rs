//! Hash-chain RANDAO helpers shared by consensus verification and validator-side chain generation.
//!
//! See <https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md>.

use types::{eip8321::consts::HASH_CHAIN_RANDAO_DST, phase0::primitives::H256};

/// Hashes a hash chain element into the element that precedes it.
///
/// A reveal is valid when `hash_chain_link(reveal) == commitment`:
///
/// ```text
/// keccak256(HASH_CHAIN_RANDAO_DST + body.hash_chain_reveal) == commitment
/// ```
#[must_use]
pub fn hash_chain_link(preimage: H256) -> H256 {
    hashing::keccak256(&[HASH_CHAIN_RANDAO_DST, preimage.as_bytes()])
}

/// Folds a hash chain reveal into the RANDAO mix.
///
/// Unlike the legacy `xor` accumulator, this cannot be undone by re-injecting a copied reveal.
#[must_use]
pub fn mix_in_hash_chain_reveal(mix: H256, reveal: H256) -> H256 {
    hashing::keccak256(&[mix.as_bytes(), reveal.as_bytes()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_chain_link_prefixes_the_domain_separation_tag() {
        let preimage = H256::repeat_byte(7);

        let mut message = HASH_CHAIN_RANDAO_DST.to_vec();
        message.extend_from_slice(preimage.as_bytes());

        assert_eq!(hash_chain_link(preimage), hashing::keccak256(&[&message]));
        assert_ne!(
            hash_chain_link(preimage),
            hashing::keccak256(&[preimage.as_bytes()])
        );
    }

    #[test]
    fn mixing_in_is_order_sensitive() {
        let mix = H256::repeat_byte(1);
        let reveal = H256::repeat_byte(2);

        assert_ne!(
            mix_in_hash_chain_reveal(mix, reveal),
            mix_in_hash_chain_reveal(reveal, mix),
        );
    }
}
