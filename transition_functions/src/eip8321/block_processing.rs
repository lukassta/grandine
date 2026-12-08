//! Block processing for EIP-8321 (hash-chain RANDAO), built on Gloas.
//!
//! Only `process_randao` and `process_operations` change. Everything else is delegated to the
//! Gloas functions, which are generic over [`PostGloasBeaconState`].
//!
//! See <https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md>.

use anyhow::{Result, ensure};
use arithmetic::{U64Ext as _, UsizeExt as _};
use bls::traits::SignatureBytes as _;
use helper_functions::{
    accessors::{self, get_beacon_proposer_index, get_current_epoch, get_randao_mix},
    eip8321::{hash_chain_link, mix_in_hash_chain_reveal},
    error::SignatureKind,
    signing::{SignForAllForksWithGenesis as _, SignForSingleFork as _},
    slot_report::SlotReport,
    verifier::{SingleVerifier, Verifier, VerifierOption},
};
use pubkey_cache::PubkeyCache;
use ssz::{Hc, SszList as _, SszListMut as _};
use types::{
    config::Config,
    eip8321::{
        beacon_state::BeaconState,
        consts::UNSET_RANDAO_COMMITMENT,
        containers::{
            BeaconBlock, BeaconBlockBody, PendingRandaoCommitment, RandaoCommitmentRegistration,
            SignedBeaconBlock, SignedRandaoCommitmentRegistration,
        },
    },
    phase0::primitives::{Slot, ValidatorIndex},
    preset::Preset,
    traits::BeaconState as _,
};

use crate::{
    altair, gloas,
    unphased::{self, Error},
};

#[cfg(feature = "metrics")]
use prometheus_metrics::METRICS;

pub fn process_block<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &mut BeaconState<P>,
    block: &Hc<BeaconBlock<P>>,
    mut verifier: impl Verifier,
    slot_report: impl SlotReport,
) -> Result<()> {
    verifier.reserve(count_required_signatures(block)?);

    custom_process_block(
        config,
        pubkey_cache,
        state,
        block,
        &mut verifier,
        slot_report,
    )?;

    verifier.finish()
}

pub fn process_block_for_gossip<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &BeaconState<P>,
    block: &SignedBeaconBlock<P>,
) -> Result<()> {
    debug_assert_eq!(state.slot, block.message.slot);

    unphased::process_block_header_for_gossip(config, state, &block.message)?;

    let public_key = accessors::public_key(state, block.message.proposer_index)?;

    SingleVerifier.verify_singular(
        block.message.signing_root(config, state),
        block.signature,
        pubkey_cache.get_or_insert(*public_key)?,
        SignatureKind::Block,
    )?;

    Ok(())
}

pub fn count_required_signatures<P: Preset>(block: &Hc<BeaconBlock<P>>) -> Result<usize> {
    altair::count_required_signatures(block)?
        .try_add(block.body.bls_to_execution_changes.len())?
        .try_add(block.body.payload_attestations.len())?
        .try_add(block.body.randao_commitment_registrations.len())
        .map_err(Into::into)
}

pub fn custom_process_block<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &mut BeaconState<P>,
    block: &Hc<BeaconBlock<P>>,
    mut verifier: impl Verifier,
    mut slot_report: impl SlotReport,
) -> Result<()> {
    #[cfg(feature = "metrics")]
    let _timer = METRICS
        .get()
        .map(|metrics| metrics.block_transition_times.start_timer());

    debug_assert_eq!(state.slot, block.slot);

    let parent_slot = state.latest_block_header().slot;

    gloas::process_parent_execution_payload(
        config,
        pubkey_cache,
        state,
        block
            .body
            .signed_execution_payload_bid
            .message
            .parent_block_hash,
        &block.body.parent_execution_requests,
    )?;

    unphased::process_block_header(config, state, block)?;

    gloas::process_withdrawals(state)?;

    gloas::process_execution_payload_bid(
        config,
        pubkey_cache,
        state,
        &block.body.signed_execution_payload_bid,
    )?;

    // > [Modified in EIP8321]
    process_randao(config, pubkey_cache, state, &block.body, &mut verifier)?;

    unphased::process_eth1_data(state, &block.body)?;

    // > [Modified in EIP8321]
    process_operations(
        config,
        pubkey_cache,
        state,
        &block.body,
        parent_slot,
        &mut verifier,
        &mut slot_report,
    )?;

    altair::process_sync_aggregate(
        config,
        pubkey_cache,
        state,
        block.body.sync_aggregate,
        verifier,
        slot_report,
    )
}

/// [`process_randao`](https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#modified-process_randao)
///
/// A proposer with a registered commitment reveals the next preimage of its hash chain.
/// Every other proposer still uses the legacy BLS reveal.
pub fn process_randao<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &mut BeaconState<P>,
    body: &BeaconBlockBody<P>,
    verifier: impl Verifier,
) -> Result<()> {
    let proposer_index = get_beacon_proposer_index(config, state)?;
    let commitment = *state.randao_commitments.get(proposer_index)?;

    if commitment == UNSET_RANDAO_COMMITMENT {
        verify_bls_randao_reveal_preconditions::<P>(body, proposer_index)?;

        // `unphased::process_randao` verifies the BLS reveal and mixes it in with `xor`.
        return unphased::process_randao(config, pubkey_cache, state, body, verifier);
    }

    if !verifier.has_option(VerifierOption::SkipRandaoVerification) {
        verify_hash_chain_reveal::<P>(body, commitment)?;
    }

    let epoch = get_current_epoch(state);
    let mix = mix_in_hash_chain_reveal(get_randao_mix(state, epoch), body.hash_chain_reveal);

    *state.randao_mixes.mod_index_mut(epoch) = mix;
    *state.randao_commitments.get_mut(proposer_index)? = body.hash_chain_reveal;

    Ok(())
}

/// [`verify_hash_chain_reveal`](https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#new-verify_hash_chain_reveal)
pub fn verify_hash_chain_reveal<P: Preset>(
    body: &BeaconBlockBody<P>,
    commitment: ssz::H256,
) -> Result<()> {
    let reveal = body.hash_chain_reveal;

    ensure!(!reveal.is_zero(), Error::<P>::HashChainRevealZero);
    ensure!(
        body.randao_reveal.is_empty(),
        Error::<P>::RandaoRevealNotInfinity
    );
    ensure!(
        hash_chain_link(reveal) == commitment,
        Error::<P>::HashChainRevealMismatch { reveal, commitment },
    );

    Ok(())
}

/// The part of [`verify_bls_randao_reveal`] that is not the BLS signature check itself.
/// The signature is verified by [`unphased::process_randao`] or [`super::verify_signatures`].
///
/// [`verify_bls_randao_reveal`]: https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#new-verify_bls_randao_reveal
fn verify_bls_randao_reveal_preconditions<P: Preset>(
    body: &BeaconBlockBody<P>,
    proposer_index: ValidatorIndex,
) -> Result<()> {
    ensure!(
        body.hash_chain_reveal.is_zero(),
        Error::<P>::HashChainRevealWithoutCommitment {
            index: proposer_index,
            reveal: body.hash_chain_reveal,
        },
    );

    Ok(())
}

/// [`process_operations`](https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#modified-process_operations)
pub fn process_operations<P: Preset, V: Verifier>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &mut BeaconState<P>,
    body: &BeaconBlockBody<P>,
    parent_slot: Slot,
    mut verifier: V,
    mut slot_report: impl SlotReport,
) -> Result<()> {
    // > [New in EIP8321]
    let in_block = body.randao_commitment_registrations.len_usize();
    let maximum = P::MAX_RANDAO_COMMITMENT_REGISTRATIONS.try_into()?;

    ensure!(
        in_block <= maximum,
        Error::<P>::TooManyOperations {
            kind: "RANDAO commitment registrations",
            maximum,
            in_block,
        },
    );

    gloas::process_operations(
        config,
        pubkey_cache,
        state,
        body,
        parent_slot,
        &mut verifier,
        &mut slot_report,
    )?;

    // > [New in EIP8321]
    for registration in body.randao_commitment_registrations.iter().copied() {
        process_randao_commitment_registration(
            config,
            pubkey_cache,
            state,
            registration,
            &mut verifier,
        )?;
    }

    Ok(())
}

/// [`process_randao_commitment_registration`](https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#new-process_randao_commitment_registration)
pub fn process_randao_commitment_registration<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &mut BeaconState<P>,
    signed_registration: SignedRandaoCommitmentRegistration,
    verifier: impl Verifier,
) -> Result<()> {
    validate_randao_commitment_registration_with_verifier(
        config,
        pubkey_cache,
        state,
        signed_registration,
        verifier,
    )?;

    let RandaoCommitmentRegistration {
        validator_index,
        commitment,
    } = signed_registration.message;

    let activation_epoch = get_current_epoch(state).try_add(P::COMMITMENT_REGISTRATION_DELAY)?;

    state
        .pending_randao_commitments
        .push(PendingRandaoCommitment {
            validator_index,
            commitment,
            activation_epoch,
        })?;

    Ok(())
}

pub fn validate_randao_commitment_registration<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &BeaconState<P>,
    signed_registration: SignedRandaoCommitmentRegistration,
) -> Result<()> {
    validate_randao_commitment_registration_with_verifier(
        config,
        pubkey_cache,
        state,
        signed_registration,
        SingleVerifier,
    )
}

pub fn validate_randao_commitment_registration_with_verifier<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &BeaconState<P>,
    signed_registration: SignedRandaoCommitmentRegistration,
    mut verifier: impl Verifier,
) -> Result<()> {
    let SignedRandaoCommitmentRegistration { message, signature } = signed_registration;
    let RandaoCommitmentRegistration {
        validator_index: index,
        commitment,
    } = message;

    // > assert index < len(state.validators)
    let public_key = accessors::public_key(state, index)?;

    ensure!(
        commitment != UNSET_RANDAO_COMMITMENT,
        Error::<P>::RandaoCommitmentUnset { index },
    );

    ensure!(
        *state.randao_commitments.get(index)? == UNSET_RANDAO_COMMITMENT,
        Error::<P>::RandaoCommitmentAlreadyRegistered { index },
    );

    ensure!(
        state
            .pending_randao_commitments
            .into_iter()
            .all(|pending| pending.validator_index != index),
        Error::<P>::RandaoCommitmentAlreadyPending { index },
    );

    verifier.verify_singular(
        message.signing_root(config, state),
        signature,
        pubkey_cache.get_or_insert(*public_key)?,
        SignatureKind::RandaoCommitmentRegistration,
    )?;

    Ok(())
}

#[cfg(test)]
mod spec_tests {
    use spec_test_utils::{BlsSetting, Case};
    use ssz::SszReadDefault;
    use test_generator::test_resources;
    use types::{
        nonstandard::Phase,
        preset::{Mainnet, Minimal},
    };

    use helper_functions::verifier::NullVerifier;

    use super::*;

    macro_rules! processing_tests {
        (
            $module_name: ident,
            $processing_function: expr,
            $operation_name: literal,
            $mainnet_glob: literal,
            $minimal_glob: literal,
        ) => {
            mod $module_name {
                use super::*;

                #[test_resources($mainnet_glob)]
                fn mainnet(case: Case) {
                    run_processing_case_specialized::<Mainnet>(case);
                }

                #[test_resources($minimal_glob)]
                fn minimal(case: Case) {
                    run_processing_case_specialized::<Minimal>(case);
                }

                fn run_processing_case_specialized<P: Preset>(case: Case) {
                    run_processing_case::<P, _>(case, $operation_name, $processing_function);
                }
            }
        };
    }

    processing_tests! {
        process_randao,
        |config, pubkey_cache, state, block: BeaconBlock<P>, bls_setting| {
            match bls_setting {
                BlsSetting::Optional | BlsSetting::Required => {
                    process_randao(config, pubkey_cache, state, &block.body, SingleVerifier)
                }
                BlsSetting::Ignored => {
                    process_randao(config, pubkey_cache, state, &block.body, NullVerifier)
                }
            }
        },
        "block",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/randao/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/randao/*/*",
    }

    processing_tests! {
        process_randao_commitment_registration,
        |config, pubkey_cache, state, registration, bls_setting| {
            match bls_setting {
                BlsSetting::Optional | BlsSetting::Required => {
                    process_randao_commitment_registration(
                        config,
                        pubkey_cache,
                        state,
                        registration,
                        SingleVerifier,
                    )
                }
                BlsSetting::Ignored => {
                    process_randao_commitment_registration(
                        config,
                        pubkey_cache,
                        state,
                        registration,
                        NullVerifier,
                    )
                }
            }
        },
        "randao_commitment_registration",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/randao_commitment_registration/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/randao_commitment_registration/*/*",
    }

    // The remaining operations are unchanged from Gloas.
    // They are run against the EIP-8321 state to make sure the Gloas functions handle it.

    processing_tests! {
        process_block_header,
        |config, _, state, block: Hc<BeaconBlock<_>>, _| unphased::process_block_header(config, state, &block),
        "block",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/block_header/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/block_header/*/*",
    }

    processing_tests! {
        process_proposer_slashing,
        |config, pubkey_cache, state, proposer_slashing, _| {
            gloas::process_proposer_slashing(
                config,
                pubkey_cache,
                state,
                proposer_slashing,
                SingleVerifier,
                helper_functions::slot_report::NullSlotReport,
            )
        },
        "proposer_slashing",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/proposer_slashing/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/proposer_slashing/*/*",
    }

    processing_tests! {
        process_attester_slashing,
        |config, pubkey_cache, state, attester_slashing: types::gloas::containers::AttesterSlashing<P>, _| {
            gloas::process_attester_slashing(
                config,
                pubkey_cache,
                state,
                &attester_slashing,
                SingleVerifier,
                helper_functions::slot_report::NullSlotReport,
            )
        },
        "attester_slashing",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/attester_slashing/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/attester_slashing/*/*",
    }

    processing_tests! {
        process_bls_to_execution_change,
        |config, pubkey_cache, state, bls_to_execution_change, _| {
            crate::capella::process_bls_to_execution_change(
                config,
                pubkey_cache,
                state,
                bls_to_execution_change,
                SingleVerifier,
            )
        },
        "address_change",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/bls_to_execution_change/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/bls_to_execution_change/*/*",
    }

    processing_tests! {
        process_voluntary_exit,
        |config, pubkey_cache, state, voluntary_exit, _| {
            crate::electra::process_voluntary_exit(
                config,
                pubkey_cache,
                state,
                voluntary_exit,
                SingleVerifier,
            )
        },
        "voluntary_exit",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/voluntary_exit/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/voluntary_exit/*/*",
    }

    processing_tests! {
        process_voluntary_exit_churn,
        |config, pubkey_cache, state, voluntary_exit, _| {
            crate::electra::process_voluntary_exit(
                config,
                pubkey_cache,
                state,
                voluntary_exit,
                SingleVerifier,
            )
        },
        "voluntary_exit",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/voluntary_exit_churn/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/voluntary_exit_churn/*/*",
    }

    processing_tests! {
        process_sync_aggregate,
        |config, pubkey_cache, state, sync_aggregate, _| {
            altair::process_sync_aggregate(
                config,
                pubkey_cache,
                state,
                sync_aggregate,
                SingleVerifier,
                helper_functions::slot_report::NullSlotReport,
            )
        },
        "sync_aggregate",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/sync_aggregate/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/sync_aggregate/*/*",
    }

    processing_tests! {
        process_execution_payload_bid,
        |config, pubkey_cache, state, execution_payload_bid, _| {
            gloas::process_execution_payload_bid(
                config,
                pubkey_cache,
                state,
                &execution_payload_bid,
            )
        },
        "execution_payload_bid",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/execution_payload_bid/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/execution_payload_bid/*/*",
    }

    processing_tests! {
        process_payload_attestation,
        |config, pubkey_cache, state, payload_attestation, _| {
            gloas::process_payload_attestation(
                config,
                pubkey_cache,
                state,
                &payload_attestation,
                SingleVerifier,
            )
        },
        "payload_attestation",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/payload_attestation/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/payload_attestation/*/*",
    }

    processing_tests! {
        process_parent_execution_payload,
        |config, pubkey_cache, state, block: BeaconBlock<P>, _| gloas::process_parent_execution_payload(
            config,
            pubkey_cache,
            state,
            block.body.signed_execution_payload_bid.message.parent_block_hash,
            &block.body.parent_execution_requests,
        ),
        "block",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/parent_execution_payload/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/parent_execution_payload/*/*",
    }

    processing_tests! {
        process_deposit_request,
        |_, _, state, deposit_request, _| crate::fulu::process_deposit_request(state, deposit_request),
        "deposit_request",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/deposit_request/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/deposit_request/*/*",
    }

    processing_tests! {
        process_withdrawal_request,
        |config, _, state, withdrawal_request, _| crate::electra::process_withdrawal_request(config, state, withdrawal_request),
        "withdrawal_request",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/withdrawal_request/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/withdrawal_request/*/*",
    }

    processing_tests! {
        process_consolidation_request,
        |config, _, state, consolidation_request, _| crate::electra::process_consolidation_request(config, state, consolidation_request),
        "consolidation_request",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/consolidation_request/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/consolidation_request/*/*",
    }

    processing_tests! {
        process_builder_deposit_request,
        |config, pubkey_cache, state, builder_deposit_request, _| gloas::process_builder_deposit_request(config, pubkey_cache, state, builder_deposit_request),
        "builder_deposit_request",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/builder_deposit_request/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/builder_deposit_request/*/*",
    }

    processing_tests! {
        process_builder_exit_request,
        |config, _, state, builder_exit_request, _| gloas::process_builder_exit_request(config, state, builder_exit_request),
        "builder_exit_request",
        "consensus-spec-tests/tests/mainnet/eip8321/operations/builder_exit_request/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/operations/builder_exit_request/*/*",
    }

    #[test_resources("consensus-spec-tests/tests/mainnet/eip8321/operations/attestation/*/*")]
    fn mainnet_attestation(case: Case) {
        run_attestation_case::<Mainnet>(case);
    }

    #[test_resources("consensus-spec-tests/tests/minimal/eip8321/operations/attestation/*/*")]
    fn minimal_attestation(case: Case) {
        run_attestation_case::<Minimal>(case);
    }

    #[test_resources("consensus-spec-tests/tests/mainnet/eip8321/operations/withdrawals/*/*")]
    fn mainnet_withdrawals(case: Case) {
        run_withdrawals_case::<Mainnet>(case);
    }

    #[test_resources("consensus-spec-tests/tests/minimal/eip8321/operations/withdrawals/*/*")]
    fn minimal_withdrawals(case: Case) {
        run_withdrawals_case::<Minimal>(case);
    }

    fn config<P: Preset>(state: &BeaconState<P>) -> Config {
        P::default_config().upgrade_once(Phase::Eip8321, state.fork.epoch)
    }

    fn run_processing_case<P: Preset, O: SszReadDefault>(
        case: Case,
        operation_name: &str,
        processing_function: impl FnOnce(
            &Config,
            &PubkeyCache,
            &mut BeaconState<P>,
            O,
            BlsSetting,
        ) -> Result<()>,
    ) {
        // `operations/randao/keccak256_known_answer` checks the pyspec hash function and ships
        // only a manifest. `helper_functions::eip8321` covers Keccak-256 with its own tests.
        if !case.exists("pre") {
            return;
        }

        let pubkey_cache = PubkeyCache::default();
        let mut state = case.ssz_default("pre");
        let operation = case.ssz_default(operation_name);
        let post_option = case.try_ssz_default("post");
        let bls_setting = case.meta().bls_setting;
        let config = config(&state);

        let result =
            processing_function(&config, &pubkey_cache, &mut state, operation, bls_setting)
                .map(|()| state);

        if let Some(expected_post) = post_option {
            let actual_post = result.expect("operation processing should succeed");
            assert_eq!(actual_post, expected_post);
        } else {
            result.expect_err("operation processing should fail");
        }
    }

    fn run_attestation_case<P: Preset>(case: Case) {
        let pubkey_cache = PubkeyCache::default();
        let mut state: BeaconState<P> = case.ssz_default("pre");
        let attestation = case.ssz_default("attestation");
        let post_option = case.try_ssz_default("post");
        let meta = case.meta();
        let config = config(&state);

        let result = process_attestation(&config, &pubkey_cache, &mut state, &attestation, &meta)
            .map(|()| state);

        if let Some(expected_post) = post_option {
            let actual_post = result.expect("attestation processing should succeed");
            assert_eq!(actual_post, expected_post);
        } else {
            result.expect_err("attestation processing should fail");
        }
    }

    fn process_attestation<P: Preset>(
        config: &Config,
        pubkey_cache: &PubkeyCache,
        state: &mut BeaconState<P>,
        attestation: &types::gloas::containers::Attestation<P>,
        meta: &spec_test_utils::Meta,
    ) -> Result<()> {
        match meta.bls_setting {
            BlsSetting::Optional | BlsSetting::Required => {
                gloas::validate_attestation_with_verifier(
                    config,
                    pubkey_cache,
                    state,
                    attestation,
                    SingleVerifier,
                )?;
            }
            BlsSetting::Ignored => {
                gloas::validate_attestation_with_verifier(
                    config,
                    pubkey_cache,
                    state,
                    attestation,
                    NullVerifier,
                )?;
            }
        }

        // The bid is not processed here, so the bid in the state
        // is still the parent block's bid and its slot is the parent block's slot.
        let parent_slot = meta
            .parent_slot
            .unwrap_or(state.latest_execution_payload_bid.slot);

        gloas::apply_attestation(
            config,
            state,
            attestation,
            parent_slot,
            helper_functions::slot_report::NullSlotReport,
        )
    }

    fn run_withdrawals_case<P: Preset>(case: Case) {
        let mut state = case.ssz_default::<BeaconState<P>>("pre");
        let post_option = case.try_ssz_default("post");

        let result = gloas::process_withdrawals(&mut state).map(|()| state);

        if let Some(expected_post) = post_option {
            let actual_post = result.expect("withdrawals processing should succeed");
            assert_eq!(actual_post, expected_post);
        } else {
            result.expect_err("withdrawals processing should fail");
        }
    }
}
