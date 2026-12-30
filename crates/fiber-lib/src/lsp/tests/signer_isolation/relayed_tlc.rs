//! A TLC relayed by an outside payer into a hosted tenant's private channel.

use std::time::Duration;

use fiber_json_types::{ChannelSigningStatus, ChannelSigningTransition, InvoiceResult};
use fiber_lsp_sdk::ChannelSigningContent;
use jsonrpsee::{core::client::ClientT, rpc_params};

use crate::{
    fiber::{config, payment::SendPaymentCommand},
    fiber_types::{ChannelState, Hash256, HopHint, PaymentStatus},
    tests::{
        establish_channel_between_nodes, wait_until_node_supports_trampoline_routing,
        ChannelParameters, NetworkNode, HUGE_CKB_AMOUNT,
    },
};

use super::{open_hosted_external_channel, ExternalSignerClient, TestLspFixture};

#[tokio::test]
async fn hosted_tenant_channel_refuses_a_relayed_tlc() {
    let mut fixture = TestLspFixture::new("relayed-tlc").await;
    let mut payer = NetworkNode::new_with_node_name("relayed-tlc-payer").await;
    payer.connect_to(&mut fixture.public_t).await;
    establish_channel_between_nodes(
        &mut fixture.public_t,
        &mut payer,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_until_node_supports_trampoline_routing(&payer, &fixture.public_t).await;

    let (_, _, _, client) = fixture.register_tenant(1).await;
    let (channel_id, sdk) = open_hosted_external_channel(&fixture, &client).await;
    sdk.finish_opening(&fixture.public_t, channel_id).await;
    let state = fixture.public_t.get_channel_actor_state(channel_id);
    assert_eq!(state.state, ChannelState::ChannelReady);
    let hint = HopHint {
        pubkey: fixture.public_t.pubkey,
        channel_outpoint: state.must_get_funding_transaction_outpoint(),
        fee_rate: config::DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
        tlc_expiry_delta: config::DEFAULT_TLC_EXPIRY_DELTA,
    };

    let payment_hash = payer
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(state.get_remote_pubkey()),
            amount: Some(1_000_000),
            keysend: Some(true),
            hop_hints: Some(vec![hint]),
            ..Default::default()
        })
        .await
        .expect("the outside payer starts the payment")
        .payment_hash;

    let mut status = PaymentStatus::Inflight;
    for _ in 0..300 {
        status = payer.get_payment_status(payment_hash).await;
        if status == PaymentStatus::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, PaymentStatus::Failed, "the relay is refused");
    let tlcs = fixture
        .public_t
        .get_channel_actor_state(channel_id)
        .tlc_state
        .all_tlcs()
        .count();
    assert_eq!(tlcs, 0, "no TLC entered the hosted tenant channel");
}

async fn inspect_pending_unauthorized_signing(
    sdk: &ExternalSignerClient,
    channel_id: Hash256,
) -> (Option<String>, String, String) {
    let mut pending = None;
    for _ in 0..50 {
        if let Ok(result) = sdk.get_signing_status(channel_id).await {
            if matches!(
                result.status,
                ChannelSigningStatus::SignatureRequired { .. }
            ) {
                pending = Some(result.status);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let Some(ChannelSigningStatus::SignatureRequired {
        request_id,
        content,
        transition,
        settlement,
        session_evidence,
    }) = pending
    else {
        return (None, String::from("none"), String::from("not_attempted"));
    };
    let request_id_str = format!("{request_id:?}");
    let signing_diag = format!("SignatureRequired(transition={transition:?})");
    let m = fiber_lsp_sdk::json::musig2_from_rpc(content).expect("musig2 content");
    let session =
        fiber_lsp_sdk::json::session_evidence_from_rpc(session_evidence).expect("session");
    let mut sdk_reject_diag = String::from("missing_settlement");
    if let Some(settlement) = settlement {
        let (data, local_settlement_key, remote_settlement_key, for_remote) =
            fiber_lsp_sdk::json::settlement_from_rpc(&settlement).expect("settlement");
        let context = fiber_lsp_sdk::CommitmentContext {
            transition: if transition == ChannelSigningTransition::SendCommitmentSigned {
                crate::fiber_types::ChannelSigningTransition::SendCommitmentSigned
            } else {
                crate::fiber_types::ChannelSigningTransition::CompleteReceivedCommitment
            },
            session,
            settlement: fiber_lsp_sdk::OwnedSettlementBinding {
                data,
                local_settlement_key,
                remote_settlement_key,
                for_remote: Some(for_remote),
            },
        };
        let now = crate::now_timestamp_as_millis_u64();
        let res = sdk
            .signer
            .prepare_commitment(ChannelSigningContent::Musig2(m), context, now)
            .await;
        sdk_reject_diag = format!("{res:?}");
    }
    (Some(request_id_str), signing_diag, sdk_reject_diag)
}

async fn assert_trampoline_attempt_refused_on_hosted_channel(
    name: &str,
    keysend: Option<bool>,
    payment_hash_input: Option<Hash256>,
) {
    let mut fixture = TestLspFixture::new(name).await;
    let mut payer = NetworkNode::new_with_node_name(&format!("{name}-payer")).await;
    payer.connect_to(&mut fixture.public_t).await;
    establish_channel_between_nodes(
        &mut fixture.public_t,
        &mut payer,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_until_node_supports_trampoline_routing(&payer, &fixture.public_t).await;

    let (_, _, _, client) = fixture.register_tenant(1).await;
    let (channel_id, sdk) = open_hosted_external_channel(&fixture, &client).await;
    sdk.finish_opening(&fixture.public_t, channel_id).await;
    let state = fixture.public_t.get_channel_actor_state(channel_id);
    assert_eq!(state.state, ChannelState::ChannelReady);

    // No hop_hints: outside payer knows only public_t pubkey and tenant pubkey.
    let payment_hash = payer
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(state.get_remote_pubkey()),
            amount: Some(1_000_000),
            payment_hash: payment_hash_input,
            keysend,
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![fixture.public_t.pubkey]),
            ..Default::default()
        })
        .await
        .expect("the outside payer starts the trampoline payment")
        .payment_hash;

    let mut status = PaymentStatus::Inflight;
    let mut tlcs = 0usize;
    for _ in 0..100 {
        status = payer.get_payment_status(payment_hash).await;
        tlcs = fixture
            .public_t
            .get_channel_actor_state(channel_id)
            .tlc_state
            .all_tlcs()
            .count();
        if status == PaymentStatus::Failed || tlcs > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let (_, signing_diag, sdk_reject_diag) = if tlcs > 0 {
        inspect_pending_unauthorized_signing(&sdk, channel_id).await
    } else {
        (None, String::from("none"), String::from("not_attempted"))
    };

    let public_state = fixture.public_t.get_channel_actor_state(channel_id);
    let waiting_ack = public_state.is_waiting_tlc_ack();
    assert_eq!(
        (status, tlcs, waiting_ack),
        (PaymentStatus::Failed, 0, false),
        "trampoline relay must not enter hosted tenant channel (status={status:?}, tlcs={tlcs}, waiting_tlc_ack={waiting_ack}, signing={signing_diag}, sdk_prepare_commitment={sdk_reject_diag})"
    );
}

#[tokio::test]
async fn hosted_tenant_channel_refuses_trampoline_keysend() {
    assert_trampoline_attempt_refused_on_hosted_channel(
        "relayed-trampoline-keysend",
        Some(true),
        None,
    )
    .await;
}

#[tokio::test]
async fn hosted_tenant_channel_refuses_trampoline_unregistered_hash() {
    assert_trampoline_attempt_refused_on_hosted_channel(
        "relayed-trampoline-hash",
        None,
        Some(Hash256::from([0xab; 32])),
    )
    .await;
}

#[tokio::test]
async fn hosted_tenant_channel_not_stalled_for_authorized_invoice_after_trampoline_probe() {
    let mut fixture = TestLspFixture::new("relayed-trampoline-stall").await;
    let mut payer = NetworkNode::new_with_node_name("relayed-trampoline-stall-payer").await;
    payer.connect_to(&mut fixture.public_t).await;
    establish_channel_between_nodes(
        &mut fixture.public_t,
        &mut payer,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_until_node_supports_trampoline_routing(&payer, &fixture.public_t).await;

    let (_, _, _, client) = fixture.register_tenant(1).await;
    let (channel_id, sdk) = open_hosted_external_channel(&fixture, &client).await;
    sdk.finish_opening(&fixture.public_t, channel_id).await;
    let state = fixture.public_t.get_channel_actor_state(channel_id);
    assert_eq!(state.state, ChannelState::ChannelReady);

    // 1. Outside payer sends an unauthorized trampoline payment (unregistered hash, no hop_hints).
    let unauth_hash = payer
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(state.get_remote_pubkey()),
            amount: Some(1_000_000),
            payment_hash: Some(Hash256::from([0xab; 32])),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![fixture.public_t.pubkey]),
            ..Default::default()
        })
        .await
        .expect("start unauthorized trampoline payment")
        .payment_hash;

    let mut unauth_status = PaymentStatus::Inflight;
    let mut unauth_tlcs = 0usize;
    for _ in 0..50 {
        unauth_status = payer.get_payment_status(unauth_hash).await;
        unauth_tlcs = fixture
            .public_t
            .get_channel_actor_state(channel_id)
            .tlc_state
            .all_tlcs()
            .count();
        if unauth_status == PaymentStatus::Failed || unauth_tlcs > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let (stuck_request_id, signing_diag, sdk_reject_diag) = if unauth_tlcs > 0 {
        inspect_pending_unauthorized_signing(&sdk, channel_id).await
    } else {
        (None, String::from("none"), String::from("not_attempted"))
    };

    // 2. Tenant now issues and authorizes a legitimate hosted invoice; payer pays it.
    let legit_preimage = Hash256::from([0xcd; 32]);
    let invoice: InvoiceResult = client
        .request(
            "new_invoice",
            rpc_params![serde_json::json!({
                "amount": "0x3e8",
                "currency": "Fibd",
                "payment_preimage": legit_preimage,
                "expiry": "0xe10",
            })],
        )
        .await
        .expect("create legitimate hosted tenant invoice");
    let legit_hash: Hash256 = invoice.invoice.data.payment_hash.into();
    crate::fiber::tests::external_signer_restart::approve_fixture_payment(
        &sdk.signer,
        legit_hash,
        legit_preimage,
        1_000,
        true,
    )
    .await;

    let legit_payment = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.invoice_address),
            max_fee_amount: Some(500),
            ..Default::default()
        })
        .await
        .expect("payer starts legitimate hosted invoice payment");
    assert_eq!(legit_payment.payment_hash, legit_hash);

    // Sign any non-stuck signing request; never sign the unauthorized TLC.
    let mut legit_status = PaymentStatus::Inflight;
    for _ in 0..80 {
        if let Ok(result) = sdk.get_signing_status(channel_id).await {
            if let ChannelSigningStatus::SignatureRequired { request_id, .. } = &result.status {
                let is_stuck = stuck_request_id
                    .as_deref()
                    .is_some_and(|stuck| stuck == format!("{request_id:?}"));
                if !is_stuck {
                    sdk.try_sign_pending(channel_id).await;
                }
            }
        }
        legit_status = payer.get_payment_status(legit_hash).await;
        if matches!(legit_status, PaymentStatus::Success | PaymentStatus::Failed) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let legit_invoice: serde_json::Value = client
        .request(
            "get_invoice",
            rpc_params![serde_json::json!({ "payment_hash": legit_hash })],
        )
        .await
        .expect("query legitimate invoice status");
    let legit_invoice_status = legit_invoice
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let current_request_id = sdk.get_signing_status(channel_id).await.ok().and_then(|r| {
        match r.status {
            ChannelSigningStatus::SignatureRequired { request_id, .. } => {
                Some(format!("{request_id:?}"))
            }
            _ => None,
        }
    });
    let still_stuck_on_same_request =
        stuck_request_id.is_some() && current_request_id == stuck_request_id;
    let public_state = fixture.public_t.get_channel_actor_state(channel_id);
    let waiting_ack = public_state.is_waiting_tlc_ack();
    let final_tlcs = public_state.tlc_state.all_tlcs().count();
    let final_unauth_status = payer.get_payment_status(unauth_hash).await;

    assert_eq!(
        (final_unauth_status, legit_status, legit_invoice_status),
        (PaymentStatus::Failed, PaymentStatus::Success, "Paid"),
        "unauthorized trampoline probe stalled legitimate hosted invoice payment \
         (unauth_status={final_unauth_status:?}, unauth_tlcs={unauth_tlcs}, \
         waiting_tlc_ack={waiting_ack}, final_tlcs={final_tlcs}, \
         still_stuck_on_unauth_request={still_stuck_on_same_request}, \
         signing={signing_diag}, sdk_prepare_commitment={sdk_reject_diag}, \
         legit_status={legit_status:?}, legit_invoice_status={legit_invoice_status})"
    );
}
