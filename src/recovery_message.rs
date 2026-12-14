use alloy::{
    primitives::{Address, Bytes, TxHash},
    rpc::types::TransactionReceipt,
    sol_types::SolEvent,
};
use cctp_rs::{
    AttestationStatus, CctpV2, MessageTransmitterV2::MessageSent, ParsedV2Message, UsdcAmount,
    V2AttestationResponse, V2Message,
};

use crate::routes::RouteConfig;

#[derive(Debug, thiserror::Error)]
pub(crate) enum BurnError {
    #[error("source burn transaction reverted")]
    Reverted,
    #[error("receipt does not match the requested direct TokenMessenger burn")]
    WrongTransaction,
    #[error("expected exactly one MessageSent event from the source transmitter")]
    AmbiguousEvent,
    #[error("invalid source MessageSent event")]
    InvalidEvent(#[from] alloy::sol_types::Error),
    #[error("invalid CCTP v2 burn message")]
    InvalidMessage(#[from] cctp_rs::ParseMessageError),
    #[error("could not resolve CCTP v2 route metadata")]
    Route(#[from] cctp_rs::CctpError),
    #[error("source event is not a direct, permissionless native USDC burn for this route")]
    UnsupportedBurn,
    #[error("expected exactly one Iris message for this burn")]
    AmbiguousAttestation,
    #[error("Circle reported a failed attestation")]
    FailedAttestation,
    #[error("inconsistent or incomplete Iris attestation")]
    InvalidAttestation,
    #[error("attested message does not match the source burn")]
    Mismatch,
}

pub(crate) struct SourceBurn(ParsedV2Message);

pub(crate) struct AttestedBurn {
    pub(crate) message: Bytes,
    pub(crate) attestation: Bytes,
    pub(crate) recipient: Address,
    pub(crate) amount: UsdcAmount,
    pub(crate) fee: UsdcAmount,
    pub(crate) max_fee: UsdcAmount,
    pub(crate) finality: u32,
}

impl SourceBurn {
    pub(crate) fn from_receipt(
        route: RouteConfig,
        burn_tx: TxHash,
        receipt: &TransactionReceipt,
    ) -> Result<Self, BurnError> {
        if !receipt.status() {
            return Err(BurnError::Reverted);
        }
        let source = route.cctp_route().source_chain();
        if receipt.transaction_hash != burn_tx
            || receipt.to != Some(source.token_messenger_v2_address()?)
        {
            return Err(BurnError::WrongTransaction);
        }
        let transmitter = source.message_transmitter_v2_address()?;
        let mut events = receipt.inner.logs().iter().filter(|log| {
            log.address() == transmitter && log.topic0() == Some(&MessageSent::SIGNATURE_HASH)
        });
        let event = events.next().ok_or(BurnError::AmbiguousEvent)?;
        if events.next().is_some() || event.removed {
            return Err(BurnError::AmbiguousEvent);
        }
        if event.transaction_hash != Some(burn_tx)
            || event.block_hash != receipt.block_hash
            || event.block_number != receipt.block_number
            || event.transaction_index != receipt.transaction_index
        {
            return Err(BurnError::WrongTransaction);
        }
        let message = MessageSent::decode_log_validate(&event.inner)?.data.message;
        Self::parse(route, receipt.from, &message)
    }

    fn parse(route: RouteConfig, sender: Address, bytes: &[u8]) -> Result<Self, BurnError> {
        let message = ParsedV2Message::parse(bytes)?;
        let header = message.header();
        let body = message.body();
        let sdk = route.cctp_route();
        if header.source_domain() != sdk.source_domain_id()?
            || header.destination_domain() != sdk.destination_domain_id()?
            || header.sender() != sdk.source_chain().token_messenger_v2_address()?.into_word()
            || header.recipient()
                != sdk
                    .destination_chain()
                    .token_messenger_v2_address()?
                    .into_word()
            || !header.destination_caller().is_zero()
            || !header.has_placeholder_nonce()
            || header.finality_threshold_executed() != 0
            || !matches!(header.min_finality_threshold(), 1000 | 2000)
            || body.burn_token() != route.default_usdc().into_word()
            || body.message_sender() != sender.into_word()
            || body.mint_recipient().is_zero()
            || body.amount().is_zero()
            || body.max_fee() >= body.amount()
            || !body.fee_executed().is_zero()
            || !body.expiration_block().is_zero()
            || body.has_hooks()
        {
            return Err(BurnError::UnsupportedBurn);
        }
        Ok(Self(message))
    }

    // None means Iris has not issued a signed message yet. Never select the
    // first complete sibling from a multi-message transaction.
    pub(crate) fn match_attestation(
        self,
        response: V2AttestationResponse,
    ) -> Result<Option<AttestedBurn>, BurnError> {
        let Ok([entry]): Result<[V2Message; 1], _> = response.messages.try_into() else {
            return Err(BurnError::AmbiguousAttestation);
        };
        match entry.status {
            AttestationStatus::Pending | AttestationStatus::PendingConfirmations => {
                if entry.attestation.is_some()
                    || entry
                        .message
                        .as_ref()
                        .is_some_and(|m| m != &self.0.encode())
                {
                    return Err(BurnError::InvalidAttestation);
                }
                return Ok(None);
            }
            AttestationStatus::Failed => return Err(BurnError::FailedAttestation),
            AttestationStatus::Complete => {}
        }
        let message = entry.message.ok_or(BurnError::InvalidAttestation)?;
        let attestation = entry
            .attestation
            .filter(|a| !a.is_empty() && a.len().is_multiple_of(65))
            .ok_or(BurnError::InvalidAttestation)?;
        let parsed = ParsedV2Message::parse(&message)?;
        let header = parsed.header();
        let body = parsed.body();
        let original = self.0.header();
        let burn = self.0.body();
        // Circle assigns nonce, executed finality, fee and expiry after the burn.
        // All other fields must match the single source event.
        if header.has_placeholder_nonce()
            || header.source_domain() != original.source_domain()
            || header.destination_domain() != original.destination_domain()
            || header.sender() != original.sender()
            || header.recipient() != original.recipient()
            || header.destination_caller() != original.destination_caller()
            || header.min_finality_threshold() != original.min_finality_threshold()
            || header.finality_threshold_executed() < original.min_finality_threshold()
            || !matches!(header.finality_threshold_executed(), 1000 | 2000)
            || body.burn_token() != burn.burn_token()
            || body.mint_recipient() != burn.mint_recipient()
            || body.message_sender() != burn.message_sender()
            || body.amount() != burn.amount()
            || body.max_fee() != burn.max_fee()
            || body.fee_executed() > burn.max_fee()
            || body.hook_data() != burn.hook_data()
        {
            return Err(BurnError::Mismatch);
        }
        Ok(Some(AttestedBurn {
            message,
            attestation,
            recipient: Address::from_word(body.mint_recipient()),
            amount: UsdcAmount::from_atomic(body.amount()),
            fee: UsdcAmount::from_atomic(body.fee_executed()),
            max_fee: UsdcAmount::from_atomic(body.max_fee()),
            finality: header.finality_threshold_executed(),
        }))
    }
}
