//! Epoch processing for EIP-8321 (hash-chain RANDAO), built on Gloas.
//!
//! Identical to Gloas apart from the new [`process_pending_randao_commitments`] step.

use anyhow::Result;
use arithmetic::{NonZeroExt as _, U64Ext as _};
use helper_functions::accessors::{get_current_epoch, get_next_epoch};
use pubkey_cache::PubkeyCache;
use ssz::{PersistentProgressiveList, SszHash as _, SszListMut as _};
use try_from_iterator::TryFromIterator as _;
use typenum::Unsigned as _;
use types::{
    capella::containers::HistoricalSummary, config::Config, eip8321::beacon_state::BeaconState,
    nonstandard::RelativeEpoch, preset::Preset, traits::BeaconState as _,
};

use crate::{
    altair::{self, EpochDeltasForTransition},
    electra, fulu, gloas, unphased,
};

#[cfg(feature = "metrics")]
use prometheus_metrics::METRICS;

/// [`process_epoch`](https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#modified-process_epoch)
pub fn process_epoch<P: Preset>(
    config: &Config,
    pubkey_cache: &PubkeyCache,
    state: &mut BeaconState<P>,
) -> Result<()> {
    #[cfg(feature = "metrics")]
    let _timer = METRICS
        .get()
        .map(|metrics| metrics.epoch_processing_times.start_timer());

    let (statistics, mut summaries, participation) = altair::statistics_and_summaries(state)?;

    altair::process_justification_and_finalization(state, statistics)?;

    altair::process_inactivity_updates(
        config,
        state,
        summaries.iter().copied(),
        participation.iter().copied(),
    )?;

    // Epoch deltas must be computed after `process_justification_and_finalization` and
    // `process_inactivity_updates` because they depend on updated values of
    // `BeaconState.finalized_checkpoint` and `BeaconState.inactivity_scores`.
    let epoch_deltas: Vec<EpochDeltasForTransition> = altair::epoch_deltas::<P, _>(
        config,
        P::INACTIVITY_PENALTY_QUOTIENT_BELLATRIX,
        altair::EpochRewardScalars::new(state, statistics)?,
        summaries.iter().copied(),
        participation
            .iter()
            .map(|participation| participation.previous),
        state.inactivity_scores.into_iter().copied(),
    )?;

    unphased::process_rewards_and_penalties(state, epoch_deltas)?;
    electra::process_registry_updates(config, state, summaries.as_mut_slice())?;

    // > [New in EIP8321]
    process_pending_randao_commitments(state)?;

    electra::process_slashings::<_, ()>(state, summaries)?;
    unphased::process_eth1_data_reset(state)?;
    gloas::process_pending_deposits(config, pubkey_cache, state)?;
    electra::process_pending_consolidations(state)?;
    gloas::process_builder_pending_payments(state)?;
    electra::process_effective_balance_updates(state)?;
    unphased::process_slashings_reset(state)?;
    unphased::process_randao_mixes_reset(state)?;
    process_historical_summaries_update(state)?;
    altair::process_participation_flag_updates(state);
    altair::process_sync_committee_updates(pubkey_cache, state)?;
    fulu::process_proposer_lookahead(config, state)?;

    let (ordered, shuffled) = gloas::process_ptc_window(state)?;

    state.cache.advance_epoch();

    if P::MinSeedLookahead::U64 == 1 {
        state.cache.active_validator_indices_ordered[RelativeEpoch::Next] = ordered.into();
        state.cache.active_validator_indices_shuffled[RelativeEpoch::Next] = shuffled.into();
    }

    Ok(())
}

/// [`process_pending_randao_commitments`](https://github.com/lukassta/consensus-specs/blob/eip8321-gloas-keccak/specs/_features/eip8321/beacon-chain.md#new-process_pending_randao_commitments)
///
/// The queue is ordered by activation epoch, so it is drained from the front.
pub fn process_pending_randao_commitments<P: Preset>(state: &mut BeaconState<P>) -> Result<()> {
    let next_epoch = get_current_epoch(state).try_add(1)?;

    let activated = state
        .pending_randao_commitments
        .into_iter()
        .take_while(|pending| pending.activation_epoch <= next_epoch)
        .count();

    for pending in state.pending_randao_commitments.into_iter().take(activated) {
        *state.randao_commitments.get_mut(pending.validator_index)? = pending.commitment;
    }

    if activated > 0 {
        state.pending_randao_commitments = PersistentProgressiveList::try_from_iter(
            state
                .pending_randao_commitments
                .into_iter()
                .skip(activated)
                .copied(),
        )?;
    }

    Ok(())
}

fn process_historical_summaries_update<P: Preset>(state: &mut BeaconState<P>) -> Result<()> {
    let next_epoch = get_next_epoch(state)?;

    // > Set historical block root accumulator.
    if next_epoch.is_multiple_of(P::EpochsPerHistoricalRoot::non_zero().into()) {
        let historical_summary = HistoricalSummary {
            block_summary_root: state.block_roots().hash_tree_root(),
            state_summary_root: state.state_roots().hash_tree_root(),
        };

        state.historical_summaries.push(historical_summary)?;
    }

    Ok(())
}

#[cfg(test)]
mod spec_tests {
    use helper_functions::misc::vec_of_default;
    use spec_test_utils::Case;
    use test_generator::test_resources;
    use types::preset::{Mainnet, Minimal};

    use super::*;

    use crate::altair::ValidatorSummary;

    macro_rules! epoch_processing_tests {
        ($module_name: ident, $sub_transition: expr, $mainnet_glob: literal, $minimal_glob: literal $(,)?) => {
            mod $module_name {
                use super::*;

                #[test_resources($mainnet_glob)]
                fn mainnet(case: Case) {
                    run::<Mainnet>(case);
                }

                #[test_resources($minimal_glob)]
                fn minimal(case: Case) {
                    run::<Minimal>(case);
                }

                fn run<P: Preset>(case: Case) {
                    run_case::<P>(case, $sub_transition);
                }
            }
        };
    }

    // > [New in EIP8321]
    epoch_processing_tests! {
        pending_randao_commitments,
        |_, state| process_pending_randao_commitments(state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/pending_randao_commitments/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/pending_randao_commitments/*/*",
    }

    epoch_processing_tests! {
        justification_and_finalization,
        |_, state| {
            let statistics = altair::statistics(state)?;
            altair::process_justification_and_finalization(state, statistics)
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/justification_and_finalization/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/justification_and_finalization/*/*",
    }

    epoch_processing_tests! {
        inactivity_updates,
        |_, state| {
            let (_, summaries, participation) = altair::statistics_and_summaries(state)?;
            altair::process_inactivity_updates(&P::default_config(), state, summaries, participation)
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/inactivity_updates/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/inactivity_updates/*/*",
    }

    epoch_processing_tests! {
        rewards_and_penalties,
        |_, state| {
            let (statistics, summaries, participation) = altair::statistics_and_summaries(state)?;

            let deltas: Vec<EpochDeltasForTransition> = altair::epoch_deltas::<P, _>(
                &P::default_config(),
                P::INACTIVITY_PENALTY_QUOTIENT_BELLATRIX,
                altair::EpochRewardScalars::new(state, statistics)?,
                summaries,
                participation.iter().map(|participation| participation.previous),
                state.inactivity_scores.into_iter().copied(),
            )?;

            unphased::process_rewards_and_penalties(state, deltas)
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/rewards_and_penalties/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/rewards_and_penalties/*/*",
    }

    epoch_processing_tests! {
        registry_updates,
        |_, state| {
            let mut summaries: Vec<ValidatorSummary> = vec_of_default(state);
            electra::process_registry_updates(&P::default_config(), state, summaries.as_mut_slice())
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/registry_updates/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/registry_updates/*/*",
    }

    epoch_processing_tests! {
        slashings,
        |_, state| {
            let (_, summaries, _) = altair::statistics_and_summaries(state)?;
            electra::process_slashings::<_, ()>(state, summaries)
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/slashings/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/slashings/*/*",
    }

    epoch_processing_tests! {
        effective_balance_updates,
        |_, state| {
            electra::process_effective_balance_updates(state)?;
            Ok(())
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/effective_balance_updates/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/effective_balance_updates/*/*",
    }

    epoch_processing_tests! {
        slashings_reset,
        |_, state| unphased::process_slashings_reset(state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/slashings_reset/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/slashings_reset/*/*",
    }

    epoch_processing_tests! {
        randao_mixes_reset,
        |_, state| unphased::process_randao_mixes_reset(state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/randao_mixes_reset/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/randao_mixes_reset/*/*",
    }

    epoch_processing_tests! {
        historical_summaries_update,
        |_, state| process_historical_summaries_update(state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/historical_summaries_update/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/historical_summaries_update/*/*",
    }

    epoch_processing_tests! {
        participation_flag_updates,
        |_, state| {
            altair::process_participation_flag_updates(state);
            Ok(())
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/participation_flag_updates/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/participation_flag_updates/*/*",
    }

    // There are no mainnet test cases for the `sync_committee_updates` sub-transition.
    #[test_resources(
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/sync_committee_updates/*/*"
    )]
    fn minimal_sync_committee_updates(case: Case) {
        run_case::<Minimal>(case, altair::process_sync_committee_updates);
    }

    epoch_processing_tests! {
        pending_deposits,
        |pubkey_cache, state| gloas::process_pending_deposits(&P::default_config(), pubkey_cache, state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/pending_deposits/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/pending_deposits/*/*",
    }

    epoch_processing_tests! {
        pending_deposits_churn,
        |pubkey_cache, state| gloas::process_pending_deposits(&P::default_config(), pubkey_cache, state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/pending_deposits_churn/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/pending_deposits_churn/*/*",
    }

    epoch_processing_tests! {
        pending_consolidations,
        |_, state| electra::process_pending_consolidations(state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/pending_consolidations/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/pending_consolidations/*/*",
    }

    epoch_processing_tests! {
        proposer_lookahead,
        |_, state| fulu::process_proposer_lookahead(&P::default_config(), state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/proposer_lookahead/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/proposer_lookahead/*/*",
    }

    epoch_processing_tests! {
        builder_pending_payments,
        |_, state| gloas::process_builder_pending_payments(state),
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/builder_pending_payments/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/builder_pending_payments/*/*",
    }

    epoch_processing_tests! {
        ptc_window,
        |_, state| {
            gloas::process_ptc_window(state)?;
            Ok(())
        },
        "consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/ptc_window/*/*",
        "consensus-spec-tests/tests/minimal/eip8321/epoch_processing/ptc_window/*/*",
    }

    #[test_resources("consensus-spec-tests/tests/mainnet/eip8321/epoch_processing/*/*/*")]
    fn mainnet_epoch_processing(case: Case) {
        run_epoch_case::<Mainnet>(case);
    }

    #[test_resources("consensus-spec-tests/tests/minimal/eip8321/epoch_processing/*/*/*")]
    fn minimal_epoch_processing(case: Case) {
        run_epoch_case::<Minimal>(case);
    }

    fn run_case<P: Preset>(
        case: Case,
        sub_transition: impl FnOnce(&PubkeyCache, &mut BeaconState<P>) -> Result<()>,
    ) {
        let pubkey_cache = PubkeyCache::default();
        let mut state = case.ssz_default("pre");
        let post_option = case.try_ssz_default("post");

        let result = sub_transition(&pubkey_cache, &mut state).map(|()| state);

        if let Some(expected_post) = post_option {
            let actual_post = result.expect("epoch processing should succeed");
            assert_eq!(actual_post, expected_post);
        } else {
            result.expect_err("epoch processing should fail");
        }
    }

    fn run_epoch_case<P: Preset>(case: Case) {
        let pubkey_cache = PubkeyCache::default();

        // Some sub-transition cases don't ship `pre_epoch`/`post_epoch` because they aren't
        // valid full-epoch transitions. Skip them.
        let Some(mut state) = case.try_ssz_default::<BeaconState<P>>("pre_epoch") else {
            return;
        };

        let post_option: Option<BeaconState<P>> = case.try_ssz_default("post_epoch");

        let result = process_epoch(&P::default_config(), &pubkey_cache, &mut state).map(|()| state);

        if let Some(expected_post) = post_option {
            let actual_post = result.expect("epoch processing should succeed");
            assert_eq!(actual_post, expected_post);
        } else {
            result.expect_err("epoch processing should fail");
        }
    }
}
