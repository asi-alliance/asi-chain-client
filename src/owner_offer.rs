use f1r3fly_models::rhoapi::cost_signature::Value;
use f1r3fly_models::rhoapi::CostSignature;
use f1r3fly_models::rust::cost_deploy_data::DeployData;
use f1r3fly_models::rust::cost_protocol_limits::offered_funded_v6_limits;
use f1r3fly_models::rust::phlo_controls::PhloControlsV1;
use f1r3fly_models::rust::phlo_intent::{
    PhloConversionCompositionV2, PhloFundingIntentV1, PhloFundingIntentV2,
    PhloFundingIntentV2Limits,
};
use f1r3fly_models::rust::phlo_schedule::{PhloGenesisPolicy, PhloScheduleV1};
use f1r3fly_models::rust::phlo_source::{PhloSourceLimits, PhloSourcePolicyV1};
use f1r3fly_models::rust::signed_phlo_deploy::OfferedFundedDeploy;
use f1r3fly_rholang::rust::interpreter::accounting::authority::cost_signature_to_sig;
use f1r3fly_rholang::rust::interpreter::accounting::phlo_execution::{
    PhloExecutionLimits, PhloResource,
};
use f1r3fly_rholang::rust::interpreter::accounting::{principal_ground_v61, SignatureChannel};
use prost::Message;

use f1r3fly_casper::rust::util::rholang::costacc::vault_payer::vault_payer;

use crate::error::{Error, Result};

const FIXED_FEE_REV: u128 = 1;

fn invalid_offer(message: impl std::fmt::Display) -> Error {
    Error::invalid("owner-direct offer", message)
}

pub(crate) fn payload(
    owner_public: &[u8],
    body: DeployData,
    phlo_limit: u64,
    phlo_price: u64,
    genesis_schedule: &PhloScheduleV1<'_>,
) -> Result<OfferedFundedDeploy> {
    let limits = offered_funded_v6_limits().envelope.payload;
    let signature = CostSignature {
        value: Some(Value::Ground(principal_ground_v61(owner_public))),
    };
    let payer = vault_payer(&signature).map_err(invalid_offer)?;
    let schedule = PhloScheduleV1 {
        actual_price: phlo_price,
        ..genesis_schedule.clone()
    };
    let acquisition_terms = schedule
        .encode(PhloGenesisPolicy::LIMITS)
        .map_err(invalid_offer)?;
    let authority = cost_signature_to_sig(&signature).map_err(invalid_offer)?;
    let location = SignatureChannel::from_sig(&authority).par.encode_to_vec();
    let ceiling = u128::from(phlo_limit)
        .checked_mul(u128::from(phlo_price))
        .and_then(|amount| amount.checked_add(FIXED_FEE_REV))
        .ok_or_else(|| invalid_offer("the REV ceiling overflows"))?;
    let source_cap = u64::try_from(ceiling)
        .map_err(|_| invalid_offer("the REV ceiling exceeds a source cap"))?;
    let mut permissions = Vec::with_capacity(schedule.classes.len());
    for class in 0..schedule.classes.len() {
        permissions.push(
            PhloResource {
                location: &location,
                class,
                acquisition_terms: &acquisition_terms,
                authority: &authority,
            }
            .wire_key(PhloExecutionLimits {
                resource_entries: 1,
                authority_nodes: limits.funding.authority_nodes,
                key_bytes: limits.funding.wire.field_bytes,
            })
            .map_err(invalid_offer)?,
        );
    }
    let source = PhloSourcePolicyV1::new(
        &payer.custody_key,
        source_cap,
        source_cap,
        true,
        permissions,
        PhloSourceLimits {
            wire: limits.funding.wire,
            resource_permissions: schedule.classes.len(),
            authority_nodes: limits.funding.authority_nodes,
        },
    )
    .map_err(invalid_offer)?;
    let schedule_commitment = schedule
        .digest(PhloGenesisPolicy::LIMITS)
        .map_err(invalid_offer)?;
    let funding = PhloFundingIntentV2 {
        base: PhloFundingIntentV1 {
            controls: PhloControlsV1 {
                limit: phlo_limit,
                price_ceiling: phlo_price,
                required_owner_ceilings: vec![phlo_price],
                permitted_schedules: vec![schedule.clone()],
            },
            schedule_commitment,
            total_exposure: ceiling,
            sources: vec![source],
        },
        grant_uses: Vec::new(),
        conversion: PhloConversionCompositionV2::NoConversion,
    }
    .encode(PhloFundingIntentV2Limits {
        wire: limits.funding.wire,
        base: limits.funding,
        grant_uses: limits.funding.wire.total_bytes / 8,
        grant_id_bytes: limits.funding.wire.field_bytes,
        quote_evidence_bytes: limits.funding.wire.field_bytes,
    })
    .map_err(invalid_offer)?;
    OfferedFundedDeploy::new(
        body,
        funding,
        i64::try_from(phlo_limit).map_err(|_| invalid_offer("the phlo limit exceeds an i64"))?,
        i64::try_from(phlo_price).map_err(|_| invalid_offer("the phlo price exceeds an i64"))?,
        limits,
    )
    .map_err(invalid_offer)
}
