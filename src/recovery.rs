//! Inspect one submitted burn and optionally relay it on the destination only.

use std::time::Duration;

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;

use alloy::{
    primitives::{Address, TxHash},
    providers::{DynProvider, Provider, ProviderBuilder},
    rpc::types::TransactionReceipt,
    signers::trezor::TrezorSigner,
    sol_types::SolValue,
};
use async_trait::async_trait;
use cctp_rs::{
    CctpV2, CctpV2Bridge, MessageTransmitterV2Contract, MintResult, V2AttestationResponse,
};
use eyre::{Result, WrapErr, ensure};

use crate::{
    Confirmation, IntentApprovalService, TerminalIntentApprovalService,
    config::{BurnArgs, BurnConfig, CliConfigService},
    provider::BridgeProviders,
    recovery_message::{AttestedBurn, SourceBurn},
    reporter::ConfiguredReporter,
    wait_for_receipt,
    wallet::{RelaySignerRuntime, TrezorWalletService, WalletAccount, WalletConfig},
};

pub(crate) enum Action {
    Status,
    Recover(WalletConfig),
}

#[derive(Clone, Copy)]
pub(crate) enum Progress<'a> {
    AwaitingReceipt,
    AwaitingAttestation,
    AlreadyReceived,
    Ready(&'a AttestedBurn),
    Intent(&'a AttestedBurn, WalletAccount),
    PreparingMint,
    Submitted(TxHash),
    Confirmed(TxHash),
}

pub(crate) async fn run(args: BurnArgs, action: Action) -> Result<()> {
    let config = CliConfigService::default().burn_config(args)?;
    let reporter = ConfiguredReporter::from_output_mode(config.output);
    let rpc = RecoveryRpc {
        providers: BridgeProviders::read_only(&config.rpc),
        config: &config,
    };
    execute(
        &config,
        action,
        &rpc,
        &TerminalIntentApprovalService,
        |event| reporter.report_recovery(&config, event),
    )
    .await
    .wrap_err_with(|| {
        format!(
            "checking burn {} on {}; do not repeat the burn",
            config.burn_tx, config.route
        )
    })
}

async fn execute<R: RecoveryRuntime>(
    config: &BurnConfig,
    action: Action,
    runtime: &R,
    approval: &impl IntentApprovalService,
    report: impl Fn(Progress<'_>) -> Result<()>,
) -> Result<()> {
    runtime.validate().await?;
    let Some(receipt) = runtime.receipt().await? else {
        return report(Progress::AwaitingReceipt);
    };
    let source = SourceBurn::from_receipt(config.route, config.burn_tx, &receipt)?;
    let Some(response) = runtime.attestation().await? else {
        return report(Progress::AwaitingAttestation);
    };
    let Some(burn) = source.match_attestation(response)? else {
        return report(Progress::AwaitingAttestation);
    };
    if runtime.received(&burn).await? {
        return report(Progress::AlreadyReceived);
    }
    if let Err(error) = runtime.simulate(&burn).await {
        if runtime.received(&burn).await? {
            return report(Progress::AlreadyReceived);
        }
        return Err(error)
            .wrap_err("destination mint simulation failed; check attestation and expiry");
    }
    let Action::Recover(wallet) = action else {
        return report(Progress::Ready(&burn));
    };
    let relay = runtime.destination_signer(wallet).await?;
    report(Progress::Intent(&burn, relay.account))?;
    approval.confirm(Confirmation::DestinationMint(burn.amount))?;
    report(Progress::PreparingMint)?;
    match runtime
        .mint_if_needed(burn, relay)
        .await
        .wrap_err("failed to relay existing burn")?
    {
        MintResult::AlreadyRelayed => report(Progress::AlreadyReceived),
        MintResult::Minted(hash) => {
            report(Progress::Submitted(hash))
                .wrap_err_with(|| format!("mint submitted: {hash}"))?;
            runtime
                .confirm_mint(hash)
                .await
                .wrap_err_with(|| format!("check destination mint {hash}"))?;
            report(Progress::Confirmed(hash))
        }
    }
}

// Deliberately no approval, source wallet, or burn capability.
#[async_trait(?Send)]
trait RecoveryRuntime {
    type Signer;
    async fn validate(&self) -> Result<()>;
    async fn receipt(&self) -> Result<Option<TransactionReceipt>>;
    async fn attestation(&self) -> Result<Option<V2AttestationResponse>>;
    async fn received(&self, burn: &AttestedBurn) -> Result<bool>;
    async fn simulate(&self, burn: &AttestedBurn) -> Result<()>;
    async fn destination_signer(
        &self,
        wallet: WalletConfig,
    ) -> Result<RelaySignerRuntime<Self::Signer>>;
    async fn mint_if_needed(
        &self,
        burn: AttestedBurn,
        relay: RelaySignerRuntime<Self::Signer>,
    ) -> Result<MintResult>;
    async fn confirm_mint(&self, hash: TxHash) -> Result<()>;
}

struct RecoveryRpc<'a> {
    providers: BridgeProviders,
    config: &'a BurnConfig,
}

impl RecoveryRpc<'_> {
    fn bridge(&self, destination: DynProvider, recipient: Address) -> CctpV2Bridge<DynProvider> {
        CctpV2Bridge::from_route(self.config.route.cctp_route())
            .source_provider(self.providers.source.clone())
            .destination_provider(destination)
            .recipient(recipient)
            .build()
    }
}

#[async_trait(?Send)]
impl RecoveryRuntime for RecoveryRpc<'_> {
    type Signer = TrezorSigner;

    async fn validate(&self) -> Result<()> {
        self.providers.validate(self.config.route).await.map(|_| ())
    }

    async fn receipt(&self) -> Result<Option<TransactionReceipt>> {
        self.providers
            .source
            .get_transaction_receipt(self.config.burn_tx)
            .await
            .wrap_err("failed to read source burn receipt")
    }

    async fn attestation(&self) -> Result<Option<V2AttestationResponse>> {
        // get_attestation selects one usable sibling. Recovery must see the
        // entire response to reject ambiguous transactions.
        let bridge = self.bridge(self.providers.destination.clone(), Address::ZERO);
        let url = bridge.create_url(self.config.burn_tx)?;
        let response = reqwest::Client::new()
            .get(url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .wrap_err("failed to reach Circle Iris")?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let messages = response
            .error_for_status()
            .wrap_err("Circle Iris request failed")?
            .json()
            .await
            .wrap_err("invalid Circle Iris response")?;
        Ok(Some(messages))
    }

    async fn received(&self, burn: &AttestedBurn) -> Result<bool> {
        self.bridge(self.providers.destination.clone(), burn.recipient)
            .is_message_received(&burn.message)
            .await
            .wrap_err("failed to check destination nonce")
    }

    async fn simulate(&self, burn: &AttestedBurn) -> Result<()> {
        let destination = &self.providers.destination;
        let contract = self
            .config
            .route
            .cctp_route()
            .destination_chain()
            .message_transmitter_v2_address()?;
        let tx = MessageTransmitterV2Contract::new(contract, destination.clone())
            .receive_message_transaction(
                burn.message.clone(),
                burn.attestation.clone(),
                burn.recipient,
            );
        let result = destination.call(tx).latest().await?;
        ensure!(
            bool::abi_decode_validate(&result)?,
            "destination rejected receiveMessage"
        );
        Ok(())
    }

    async fn destination_signer(
        &self,
        wallet: WalletConfig,
    ) -> Result<RelaySignerRuntime<Self::Signer>> {
        TrezorWalletService::destination_signer(wallet, self.config.route).await
    }

    async fn mint_if_needed(
        &self,
        burn: AttestedBurn,
        relay: RelaySignerRuntime<Self::Signer>,
    ) -> Result<MintResult> {
        let destination = ProviderBuilder::new()
            .wallet(relay.signer)
            .connect_http(self.config.rpc.destination.clone())
            .erased();
        ensure!(
            destination.get_chain_id().await? == self.config.route.destination_chain_id(),
            "destination chain changed before mint"
        );
        self.bridge(destination, burn.recipient)
            .mint_if_needed(
                burn.message.to_vec(),
                burn.attestation.to_vec(),
                relay.account.address,
            )
            .await
            .map_err(Into::into)
    }

    async fn confirm_mint(&self, hash: TxHash) -> Result<()> {
        wait_for_receipt(
            &self.providers.destination,
            hash,
            "mint",
            120,
            Duration::from_secs(2),
        )
        .await
    }
}
