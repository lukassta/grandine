use hex_literal::hex;

use crate::phase0::primitives::{DomainType, H32, H256};

pub const DOMAIN_RANDAO_COMMITMENT_REGISTRATION: DomainType = H32(hex!("11000000"));

pub const HASH_CHAIN_RANDAO_DST: &[u8] = b"HASH_CHAIN_RANDAO";

pub const UNSET_RANDAO_COMMITMENT: H256 = H256::zero();
