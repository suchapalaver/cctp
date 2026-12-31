//! Command-line tool for bridging USDC over Circle CCTP v2 with a Trezor signer.
//!
//! Users choose one of the supported routes, provide RPC endpoints for both
//! chains, review the generated bridge intent, and confirm before any
//! transaction is signed. The CLI verifies route support and provider chain IDs
//! before wallet setup so a mismatched route or RPC endpoint fails before it can
//! affect funds.

use std::{
    io::{self, Write},
    path::PathBuf,
    time::Duration,
};

use alloy::{
    primitives::{Address, TxHash, U256},
    providers::Provider,
};
use async_trait::async_trait;
use cctp_rs::{
    AttestationBytes, CctpError, CctpV2Bridge, DomainId, MintResult, PollingConfig, ReceiptPolling,
    TransferFee, TransferMode, UsdcAmount,
};
use clap::{Args, Parser, Subcommand};
use eyre::{Result, WrapErr, bail, eyre};
use serde::Serialize;
use tokio::time::sleep;

pub(crate) mod chain;
pub(crate) mod config;
mod logging;
pub(crate) mod provider;
mod recovery;
mod recovery_message;
pub(crate) mod reporter;
pub(crate) mod routes;
mod trezor_pin;
pub(crate) mod wallet;

use chain::ChainArg;
use config::{
    BridgeConfig, CliConfigService, ConfigService, ConfirmationPolicy, FastFeeCapRequest,
    OutputMode, TransferRequest,
};
#[cfg(test)]
use config::{ConfigValueSource, EnvSource, ManualFastFeeCap};
use provider::{
    AlloyProviderService, AlloyProviderValidationService, ProviderService,
    ProviderValidationService,
};
#[cfg(test)]
use provider::{BridgeContracts, ProviderValidation};
use reporter::{BridgeIntent, ConfiguredReporter, Reporter};
#[cfg(test)]
use reporter::{JsonReportSink, JsonReporter};
#[cfg(test)]
use routes::RouteConfig;
#[cfg(test)]
use wallet::{RelaySignerRuntime, SourceSignerRuntime, WalletRole};
use wallet::{ResolvedRelay, TrezorWalletService, WalletKind, WalletService};

const DEFAULT_FAST_FEE_BUFFER_PERCENT: u32 = 20;

#[derive(Debug, Parser)]
#[command(name = "cctp", version)]
#[command(about = "Bridge USDC with cctp-rs and a Trezor-backed Alloy signer")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Bridge USDC over a supported CCTP route.
    Bridge(BridgeArgs),
    /// Check a previous burn without connecting a wallet.
    Status(config::BurnArgs),
    /// Confirm and submit only the destination mint of an existing burn.
    Recover {
        #[command(flatten)]
        burn: config::BurnArgs,
        /// Zero-based Trezor address index paying for destination gas (0 = ETH address #1).
        #[arg(long)]
        relay_trezor_account: u32,
    },
}

#[derive(Debug, Args)]
struct BridgeArgs {
    /// Optional TOML config file. CLI flags override env, env overrides file.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Source chain.
    #[arg(long)]
    from: Option<ChainArg>,

    /// Destination chain.
    #[arg(long)]
    to: Option<ChainArg>,

    /// USDC amount, in decimal units, e.g. 10 or 10.25.
    #[arg(long)]
    amount: Option<String>,

    /// Destination recipient. Defaults to the Trezor account address.
    #[arg(long)]
    recipient: Option<Address>,

    #[command(flatten)]
    rpc: config::RpcArgs,

    /// Wallet backend.
    #[arg(long, value_enum)]
    wallet: Option<WalletKind>,

    /// Zero-based Trezor address index N: m/44'/60'/0'/0/N (0 = ETH address #1).
    #[arg(long)]
    trezor_account: Option<u32>,

    /// Zero-based Trezor address index N for destination gas, including fallback: m/44'/60'/0'/0/N.
    ///
    /// Defaults to --trezor-account when omitted.
    #[arg(long)]
    relay_trezor_account: Option<u32>,

    /// Override the source-chain USDC address.
    #[arg(long)]
    usdc: Option<Address>,

    /// Request fast CCTP v2 finality.
    #[arg(
        long,
        default_missing_value = "true",
        num_args = 0..=1,
        require_equals = true,
        value_parser = clap::value_parser!(bool),
    )]
    fast: Option<bool>,

    /// Optional fast-transfer fee cap in USDC decimal units.
    ///
    /// When omitted, the CLI resolves the live route fee and adds a buffer.
    #[arg(long)]
    max_fee_usdc: Option<String>,

    /// Submit receiveMessage from the Trezor account on the destination chain.
    ///
    /// By default the CLI waits for a permissionless relayer first. If the wait
    /// expires, the fallback signer pays destination gas for any mint it submits.
    #[arg(
        long,
        default_missing_value = "true",
        num_args = 0..=1,
        require_equals = true,
        value_parser = clap::value_parser!(bool),
    )]
    self_relay: Option<bool>,

    /// Maximum destination receipt checks before fallback.
    #[arg(long)]
    receive_attempts: Option<u32>,

    /// Seconds to wait after each unused nonce result, including the last.
    #[arg(long)]
    receive_interval_secs: Option<u64>,

    /// Print the bridge intent without sending transactions.
    #[arg(
        long,
        default_missing_value = "true",
        num_args = 0..=1,
        require_equals = true,
        value_parser = clap::value_parser!(bool),
    )]
    dry_run: Option<bool>,

    /// Print the bridge intent but skip the interactive CONFIRM prompt.
    ///
    /// Intended for explicit non-interactive automation. Ignored by --dry-run.
    #[arg(long)]
    yes: bool,

    /// Reporter output mode.
    #[arg(long, value_enum)]
    output: Option<OutputMode>,
}

/// Runs the `cctp` command-line application with process arguments and environment.
///
/// # Errors
///
/// Returns an error when local setup fails, such as an unreadable `.env` file
/// or an already-installed logging subscriber. Bridge commands also return
/// errors when configuration is incomplete, route or provider validation fails,
/// the operator rejects the bridge intent, wallet setup fails, or CCTP
/// approval, burn, attestation, receive polling, or minting does not complete.
pub async fn run() -> Result<()> {
    load_dotenv()?;

    logging::init().wrap_err("failed to initialize logging subscriber")?;

    let cli = Cli::parse();
    match cli.command {
        Commands::Bridge(args) => run_bridge(args).await,
        Commands::Status(args) => recovery::run(args, recovery::Action::Status).await,
        Commands::Recover {
            burn,
            relay_trezor_account,
        } => {
            recovery::run(
                burn,
                recovery::Action::Recover(wallet::WalletConfig::Trezor {
                    account: relay_trezor_account,
                }),
            )
            .await
        }
    }
}

fn load_dotenv() -> Result<()> {
    match dotenvy::dotenv() {
        Ok(_) => Ok(()),
        Err(dotenvy::Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).wrap_err("failed to load .env"),
    }
}

async fn run_bridge(args: BridgeArgs) -> Result<()> {
    let config = CliConfigService::default().bridge_config(args)?;
    BridgeApp::production(config.output)
        .run(config)
        .await
        .map(|_| ())
}

#[derive(Clone, Debug)]
struct BridgeApp<W, P, V, F, A, R> {
    wallet_service: W,
    provider_service: P,
    provider_validation_service: V,
    fee_resolution_service: F,
    approval_service: A,
    reporter: R,
}

type ProductionBridgeApp = BridgeApp<
    TrezorWalletService,
    AlloyProviderService,
    AlloyProviderValidationService,
    CctpFeeResolutionService,
    TerminalIntentApprovalService,
    ConfiguredReporter,
>;

impl ProductionBridgeApp {
    fn production(output: OutputMode) -> Self {
        Self::new(
            TrezorWalletService,
            AlloyProviderService,
            AlloyProviderValidationService,
            CctpFeeResolutionService,
            TerminalIntentApprovalService,
            ConfiguredReporter::from_output_mode(output),
        )
    }
}

impl<W, P, V, F, A, R> BridgeApp<W, P, V, F, A, R> {
    const fn new(
        wallet_service: W,
        provider_service: P,
        provider_validation_service: V,
        fee_resolution_service: F,
        approval_service: A,
        reporter: R,
    ) -> Self {
        Self {
            wallet_service,
            provider_service,
            provider_validation_service,
            fee_resolution_service,
            approval_service,
            reporter,
        }
    }
}

impl<W, P, V, F, A, R> BridgeApp<W, P, V, F, A, R>
where
    W: WalletService,
    P: ProviderService<W>,
    V: ProviderValidationService<P::Providers>,
    F: FeeResolutionService<P::Bridge>,
    A: IntentApprovalService,
    R: Reporter,
{
    async fn run(&self, config: BridgeConfig) -> Result<BridgeRunResult> {
        let validation_providers = self.provider_service.read_only_providers(&config);
        let provider_validation = self
            .provider_validation_service
            .validate(&config, &validation_providers)
            .await?;

        let source_signer = self.wallet_service.source_signer(&config).await?;
        let relay_signer = self.wallet_service.relay_signer(&config).await?;
        let source_account = source_signer.account;
        let relay_account = relay_signer.account;
        let source_signer_address = source_account.address;
        let relay = ResolvedRelay::from_config(config.relay, relay_account);
        let recipient = config.recipient.resolve(source_signer_address);

        let providers =
            self.provider_service
                .bridge_providers(&config, source_signer.signer, relay_signer);
        let fee_bridge =
            self.provider_service
                .bridge(&config, &providers, recipient, TransferMode::Standard);
        let resolved_transfer = self
            .fee_resolution_service
            .resolve(&fee_bridge, &config)
            .await
            .wrap_err("failed to resolve transfer fee policy")?;
        let bridge = self.provider_service.bridge(
            &config,
            &providers,
            recipient,
            resolved_transfer.transfer_mode(),
        );
        let contracts = self.provider_service.contracts(&bridge)?;
        let intent = BridgeIntent::new(
            &config,
            source_account,
            recipient,
            relay,
            provider_validation,
            contracts,
            resolved_transfer,
        );
        self.reporter.report_intent(&intent)?;

        if config.run_mode.is_dry_run() {
            self.reporter.report_dry_run_complete()?;
            return Ok(BridgeRunResult::DryRun);
        }

        self.approval_service
            .confirm(Confirmation::Bridge(intent.amount, config.confirmation))?;
        self.reporter.report_workflow_start()?;

        let runtime = self.provider_service.runtime(bridge, providers);
        let mut workflow = BridgeWorkflow::new(
            BridgeWorkflowConfig::new(&config, resolved_transfer.transfer_mode(), relay.into()),
            runtime,
            source_signer_address,
            recipient,
        );
        let submitted = workflow.submit_burn().await?;
        let burn_tx = submitted.burn_tx;
        let outcome = async {
            self.reporter.report_burn(config.route, burn_tx)?;
            let outcome = workflow
                .complete(submitted, |progress| {
                    self.reporter.report_progress(&intent, burn_tx, progress)
                })
                .await?;
            self.reporter.report_outcome(&outcome)?;
            Ok::<_, eyre::Report>(outcome)
        }
        .await
        .wrap_err_with(|| {
            format!(
                "Burn {burn_tx} submitted. Do not burn again. Check with {}",
                reporter::status_command(config.route, burn_tx)
            )
        })?;
        Ok(BridgeRunResult::Executed(outcome))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum BridgeRunResult {
    DryRun,
    Executed(BridgeOutcome),
}

#[derive(Clone, Debug)]
struct BridgeWorkflowConfig {
    amount: UsdcAmount,
    usdc: Address,
    transfer_mode: TransferMode,
    relay: WorkflowRelay,
    receive_polling: ReceiptPolling,
}

impl BridgeWorkflowConfig {
    const fn new(config: &BridgeConfig, transfer_mode: TransferMode, relay: WorkflowRelay) -> Self {
        Self {
            amount: config.amount,
            usdc: config.usdc,
            transfer_mode,
            relay,
            receive_polling: config.receive_polling,
        }
    }

    fn attestation_polling_config(&self) -> PollingConfig {
        if self.transfer_mode.is_fast() {
            PollingConfig::fast_transfer()
        } else {
            PollingConfig::default()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct BridgeOutcome {
    source_sender: Address,
    recipient: Address,
    token_messenger: Address,
    destination_domain: DomainId,
    approval: ApprovalOutcome,
    burn_tx: TxHash,
    attestation: AttestationOutcome,
    completion: CompletionOutcome,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ApprovalOutcome {
    Skipped { allowance: U256 },
    Sent { tx_hash: TxHash },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AttestationOutcome {
    message_len: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CompletionOutcome {
    RelayerCompleted,
    SelfRelayMinted { tx_hash: TxHash },
    SelfRelayAlreadyCompleted,
    FallbackSelfRelayMinted { tx_hash: TxHash },
    FallbackSelfRelayAlreadyCompleted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkflowRelay {
    WaitForRelayer { fallback: WorkflowRelayFallback },
    SelfRelay { submitter: Address },
}

impl From<ResolvedRelay> for WorkflowRelay {
    fn from(relay: ResolvedRelay) -> Self {
        match relay {
            ResolvedRelay::WaitForRelayer { fallback } => Self::WaitForRelayer {
                fallback: WorkflowRelayFallback::SelfRelay {
                    submitter: fallback.account().address,
                },
            },
            ResolvedRelay::SelfRelay { account } => Self::SelfRelay {
                submitter: account.address,
            },
        }
    }
}

struct BridgeWorkflow<R> {
    config: BridgeWorkflowConfig,
    runtime: R,
    source_sender: Address,
    recipient: Address,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum BridgeProgress {
    AwaitingAttestation,
    WaitingForRelayer,
    RelayWaitExpired,
    RelayCheckFailed,
    PreparingMint,
    MintSubmitted { mint_tx: TxHash },
}

struct SubmittedBurn {
    token_messenger: Address,
    destination_domain: DomainId,
    approval: ApprovalOutcome,
    burn_tx: TxHash,
}

impl<R> BridgeWorkflow<R>
where
    R: BridgeRuntime,
{
    const fn new(
        config: BridgeWorkflowConfig,
        runtime: R,
        source_sender: Address,
        recipient: Address,
    ) -> Self {
        Self {
            config,
            runtime,
            source_sender,
            recipient,
        }
    }

    async fn submit_burn(&mut self) -> Result<SubmittedBurn> {
        let token_messenger = self.runtime.token_messenger_v2_contract()?;
        let destination_domain = self.runtime.destination_domain_id()?;
        let amount = self.config.amount.atomic();

        let allowance = self
            .runtime
            .get_allowance(self.config.usdc, self.source_sender)
            .await
            .wrap_err("failed to read USDC allowance")?;

        let approval = if allowance < amount {
            let tx_hash = self
                .runtime
                .approve(self.config.usdc, self.source_sender, amount)
                .await
                .wrap_err("failed to send USDC approval transaction")?;
            self.runtime
                .wait_source_receipt(tx_hash, "approval", 120, Duration::from_secs(12))
                .await?;
            ApprovalOutcome::Sent { tx_hash }
        } else {
            ApprovalOutcome::Skipped { allowance }
        };

        let burn_tx = self
            .runtime
            .burn(amount, self.source_sender, self.config.usdc)
            .await
            .wrap_err("failed to send CCTP burn transaction")?;
        Ok(SubmittedBurn {
            token_messenger,
            destination_domain,
            approval,
            burn_tx,
        })
    }

    async fn mint_and_confirm(
        &mut self,
        message: Vec<u8>,
        attestation: AttestationBytes,
        submitter: Address,
        report: &mut impl FnMut(BridgeProgress) -> Result<()>,
    ) -> Result<MintResult> {
        report(BridgeProgress::PreparingMint)?;
        let result = self
            .runtime
            .mint_if_needed(message, attestation, submitter)
            .await
            .wrap_err("failed to self-relay CCTP mint on destination chain")?;
        if let MintResult::Minted(mint_tx) = result {
            report(BridgeProgress::MintSubmitted { mint_tx })
                .wrap_err_with(|| format!("destination mint submitted: {mint_tx}"))?;
            self.runtime
                .wait_destination_receipt(mint_tx, "mint", 120, Duration::from_secs(2))
                .await
                .wrap_err_with(|| {
                    format!("destination mint {mint_tx} was submitted but confirmation failed")
                })?;
        }
        Ok(result)
    }

    async fn complete(
        &mut self,
        submitted: SubmittedBurn,
        mut report: impl FnMut(BridgeProgress) -> Result<()>,
    ) -> Result<BridgeOutcome> {
        let SubmittedBurn {
            token_messenger,
            destination_domain,
            approval,
            burn_tx,
        } = submitted;
        self.runtime
            .wait_source_receipt(burn_tx, "burn", 120, Duration::from_secs(12))
            .await?;

        report(BridgeProgress::AwaitingAttestation)?;
        let (message, attestation) = self
            .runtime
            .get_attestation(burn_tx, self.config.attestation_polling_config())
            .await
            .wrap_err("failed to get CCTP attestation from Iris")?;
        let attestation_outcome = AttestationOutcome {
            message_len: message.len(),
        };

        let completion = match self.config.relay {
            WorkflowRelay::WaitForRelayer { fallback } => {
                report(BridgeProgress::WaitingForRelayer)?;
                match self
                    .runtime
                    .wait_for_receive(&message, self.config.receive_polling)
                    .await
                {
                    Ok(()) => CompletionOutcome::RelayerCompleted,
                    Err(CctpError::ReceiveTimeout) => {
                        report(BridgeProgress::RelayWaitExpired)?;
                        match self
                            .mint_and_confirm(
                                message,
                                attestation,
                                fallback.submitter(),
                                &mut report,
                            )
                            .await?
                        {
                            MintResult::Minted(tx_hash) => {
                                CompletionOutcome::FallbackSelfRelayMinted { tx_hash }
                            }
                            MintResult::AlreadyRelayed => {
                                CompletionOutcome::FallbackSelfRelayAlreadyCompleted
                            }
                        }
                    }
                    Err(error) => {
                        report(BridgeProgress::RelayCheckFailed)?;
                        return Err(error)
                            .wrap_err("destination receipt check failed before self-relay");
                    }
                }
            }
            WorkflowRelay::SelfRelay { submitter } => {
                match self
                    .mint_and_confirm(message, attestation, submitter, &mut report)
                    .await?
                {
                    MintResult::Minted(tx_hash) => CompletionOutcome::SelfRelayMinted { tx_hash },
                    MintResult::AlreadyRelayed => CompletionOutcome::SelfRelayAlreadyCompleted,
                }
            }
        };

        Ok(BridgeOutcome {
            source_sender: self.source_sender,
            recipient: self.recipient,
            token_messenger,
            destination_domain,
            approval,
            burn_tx,
            attestation: attestation_outcome,
            completion,
        })
    }
}

#[async_trait(?Send)]
pub(crate) trait BridgeRuntime {
    fn token_messenger_v2_contract(&self) -> Result<Address>;

    fn destination_domain_id(&self) -> Result<DomainId>;

    async fn get_allowance(&mut self, token: Address, owner: Address) -> Result<U256>;

    async fn approve(&mut self, token: Address, owner: Address, amount: U256) -> Result<TxHash>;

    async fn burn(&mut self, amount: U256, burn_sender: Address, token: Address) -> Result<TxHash>;

    async fn get_attestation(
        &mut self,
        burn_tx: TxHash,
        polling_config: PollingConfig,
    ) -> Result<(Vec<u8>, AttestationBytes)>;

    async fn wait_for_receive(
        &mut self,
        message: &[u8],
        polling: ReceiptPolling,
    ) -> cctp_rs::Result<()>;

    async fn mint_if_needed(
        &mut self,
        message: Vec<u8>,
        attestation: AttestationBytes,
        from: Address,
    ) -> Result<MintResult>;

    async fn wait_source_receipt(
        &mut self,
        tx_hash: TxHash,
        label: &str,
        max_attempts: u32,
        interval: Duration,
    ) -> Result<()>;

    async fn wait_destination_receipt(
        &mut self,
        tx_hash: TxHash,
        label: &str,
        max_attempts: u32,
        interval: Duration,
    ) -> Result<()>;
}

pub(crate) struct CctpBridgeRuntime<P>
where
    P: Provider + Clone,
{
    bridge: CctpV2Bridge<P>,
    source_provider: P,
    destination_provider: P,
}

impl<P> CctpBridgeRuntime<P>
where
    P: Provider + Clone,
{
    pub(crate) const fn new(
        bridge: CctpV2Bridge<P>,
        source_provider: P,
        destination_provider: P,
    ) -> Self {
        Self {
            bridge,
            source_provider,
            destination_provider,
        }
    }
}

#[async_trait(?Send)]
impl<P> BridgeRuntime for CctpBridgeRuntime<P>
where
    P: Provider + Clone,
{
    fn token_messenger_v2_contract(&self) -> Result<Address> {
        Ok(self.bridge.token_messenger_v2_contract()?)
    }

    fn destination_domain_id(&self) -> Result<DomainId> {
        Ok(self.bridge.destination_domain_id()?)
    }

    async fn get_allowance(&mut self, token: Address, owner: Address) -> Result<U256> {
        Ok(self.bridge.get_allowance(token, owner).await?)
    }

    async fn approve(&mut self, token: Address, owner: Address, amount: U256) -> Result<TxHash> {
        Ok(self.bridge.approve(token, owner, amount).await?)
    }

    async fn burn(&mut self, amount: U256, burn_sender: Address, token: Address) -> Result<TxHash> {
        Ok(self.bridge.burn(amount, burn_sender, token).await?)
    }

    async fn get_attestation(
        &mut self,
        burn_tx: TxHash,
        polling_config: PollingConfig,
    ) -> Result<(Vec<u8>, AttestationBytes)> {
        Ok(self.bridge.get_attestation(burn_tx, polling_config).await?)
    }

    async fn wait_for_receive(
        &mut self,
        message: &[u8],
        polling: ReceiptPolling,
    ) -> cctp_rs::Result<()> {
        self.bridge
            .wait_for_receive_with_policy(message, polling)
            .await
    }

    async fn mint_if_needed(
        &mut self,
        message: Vec<u8>,
        attestation: AttestationBytes,
        from: Address,
    ) -> Result<MintResult> {
        Ok(self
            .bridge
            .mint_if_needed(message, attestation, from)
            .await?)
    }

    async fn wait_source_receipt(
        &mut self,
        tx_hash: TxHash,
        label: &str,
        max_attempts: u32,
        interval: Duration,
    ) -> Result<()> {
        wait_for_receipt(
            &self.source_provider,
            tx_hash,
            label,
            max_attempts,
            interval,
        )
        .await
    }

    async fn wait_destination_receipt(
        &mut self,
        tx_hash: TxHash,
        label: &str,
        max_attempts: u32,
        interval: Duration,
    ) -> Result<()> {
        wait_for_receipt(
            &self.destination_provider,
            tx_hash,
            label,
            max_attempts,
            interval,
        )
        .await
    }
}

enum Confirmation {
    Bridge(UsdcAmount, ConfirmationPolicy),
    DestinationMint(UsdcAmount),
}

trait IntentApprovalService {
    fn confirm(&self, intent: Confirmation) -> Result<(), ConfirmationError>;
}

#[derive(Debug, thiserror::Error)]
enum ConfirmationError {
    #[error("bridge intent was not confirmed")]
    NotConfirmed,
    #[error("failed to write confirmation status")]
    WriteStatus(#[source] io::Error),
    #[error("failed to write confirmation prompt")]
    WritePrompt(#[source] io::Error),
    #[error("failed to flush confirmation prompt")]
    FlushPrompt(#[source] io::Error),
    #[error("failed to read confirmation input")]
    ReadInput(#[source] io::Error),
}

#[derive(Clone, Copy, Debug, Default)]
struct TerminalIntentApprovalService;

impl IntentApprovalService for TerminalIntentApprovalService {
    fn confirm(&self, intent: Confirmation) -> Result<(), ConfirmationError> {
        let mut stderr = io::stderr().lock();
        let prompt = match intent {
            Confirmation::Bridge(_, ConfirmationPolicy::SkipPrompt) => {
                return writeln!(stderr, "Confirmation skipped by --yes.")
                    .map_err(ConfirmationError::WriteStatus);
            }
            Confirmation::Bridge(amount, ConfirmationPolicy::RequireInteractive) => {
                format!("sign and submit this bridge intent for {amount} USDC")
            }
            Confirmation::DestinationMint(amount) => {
                format!("sign only the destination mint for the existing {amount} USDC burn")
            }
        };
        write!(stderr, "Type CONFIRM to {prompt}: ").map_err(ConfirmationError::WritePrompt)?;
        stderr.flush().map_err(ConfirmationError::FlushPrompt)?;
        let mut input = String::new();
        let _bytes_read = io::stdin()
            .read_line(&mut input)
            .map_err(ConfirmationError::ReadInput)?;
        validate_confirmation_input(&input)
    }
}

fn validate_confirmation_input(input: &str) -> Result<(), ConfirmationError> {
    if input.trim() == "CONFIRM" {
        Ok(())
    } else {
        Err(ConfirmationError::NotConfirmed)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResolvedTransferMode {
    Standard,
    Fast(FastTransferFeeResolution),
}

impl ResolvedTransferMode {
    const fn standard() -> Self {
        Self::Standard
    }

    const fn transfer_mode(self) -> TransferMode {
        match self {
            Self::Standard => TransferMode::Standard,
            Self::Fast(fee) => TransferMode::Fast {
                max_fee: fee.max_fee,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FastTransferFeeResolution {
    live_fee: TransferFee,
    live_fee_amount: U256,
    max_fee: U256,
    cap_source: FastFeeCapSource,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
enum FastFeeCapSource {
    LiveBuffered { buffer_percent: u32 },
    Manual,
}

fn mode_label(mode: &TransferMode) -> &'static str {
    if mode.is_fast() { "fast" } else { "standard" }
}

fn resolve_fast_transfer_fee(
    amount: UsdcAmount,
    live_fee: TransferFee,
    fee_cap: FastFeeCapRequest,
) -> Result<FastTransferFeeResolution> {
    let live_fee_amount = live_fee
        .max_fee_with_buffer_percent(amount.atomic(), 0)
        .wrap_err("failed to calculate live fast-transfer fee")?;

    let (max_fee, cap_source) = match fee_cap {
        FastFeeCapRequest::Manual(manual_cap) => {
            let manual_max_fee = manual_cap.amount.atomic();
            if manual_max_fee < live_fee_amount {
                bail!(
                    "manual fast-transfer fee cap {} USDC is below the current live fast-transfer fee {} USDC",
                    UsdcAmount::from_atomic(manual_max_fee),
                    UsdcAmount::from_atomic(live_fee_amount)
                );
            }
            (manual_max_fee, FastFeeCapSource::Manual)
        }
        FastFeeCapRequest::Auto => (
            live_fee
                .max_fee_with_buffer_percent(amount.atomic(), DEFAULT_FAST_FEE_BUFFER_PERCENT)
                .wrap_err("failed to calculate buffered fast-transfer fee cap")?,
            FastFeeCapSource::LiveBuffered {
                buffer_percent: DEFAULT_FAST_FEE_BUFFER_PERCENT,
            },
        ),
    };

    Ok(FastTransferFeeResolution {
        live_fee,
        live_fee_amount,
        max_fee,
        cap_source,
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct CctpFeeResolutionService;

#[async_trait(?Send)]
trait FeeResolutionService<B> {
    async fn resolve(&self, bridge: &B, config: &BridgeConfig) -> Result<ResolvedTransferMode>;
}

#[async_trait(?Send)]
impl<P> FeeResolutionService<CctpV2Bridge<P>> for CctpFeeResolutionService
where
    P: Provider + Clone,
{
    async fn resolve(
        &self,
        bridge: &CctpV2Bridge<P>,
        config: &BridgeConfig,
    ) -> Result<ResolvedTransferMode> {
        match config.transfer {
            TransferRequest::Standard => Ok(ResolvedTransferMode::standard()),
            TransferRequest::Fast { fee_cap } => {
                let live_fee = bridge
                    .get_fast_transfer_fee()
                    .await
                    .wrap_err_with(|| {
                        format!(
                            "failed to fetch live fast-transfer fee for route {}",
                            config.route
                        )
                    })?
                    .ok_or_else(|| {
                        eyre!(
                            "live fast-transfer fee is unavailable for route {}; refusing to sign without fee data",
                            config.route
                        )
                    })?;
                let fee = resolve_fast_transfer_fee(config.amount, live_fee, fee_cap)?;

                Ok(ResolvedTransferMode::Fast(fee))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkflowRelayFallback {
    SelfRelay { submitter: Address },
}

impl WorkflowRelayFallback {
    const fn submitter(self) -> Address {
        match self {
            Self::SelfRelay { submitter } => submitter,
        }
    }
}

async fn wait_for_receipt<P>(
    provider: &P,
    tx_hash: TxHash,
    label: &str,
    max_attempts: u32,
    interval: Duration,
) -> Result<()>
where
    P: Provider,
{
    for _ in 1..=max_attempts {
        let receipt = provider
            .get_transaction_receipt(tx_hash)
            .await
            .wrap_err_with(|| format!("failed to poll {label} transaction receipt"))?;

        if let Some(receipt) = receipt {
            if !receipt.status() {
                bail!("{label} transaction {tx_hash} reverted");
            }
            return Ok(());
        }

        sleep(interval).await;
    }

    bail!("{label} transaction {tx_hash} was not confirmed before timeout");
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests use explicit expect messages to assert setup and validation invariants"
)]
mod tests {
    use super::*;
    use crate::routes::ROUTE_CATALOG;
    use crate::wallet::{RelayConfig, RelayFallbackConfig, WalletConfig};
    use alloy::primitives::address;
    use alloy_chains::NamedChain;
    use cctp_rs::{AmountError, FeeBps};
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    const MAINNET_USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");

    #[derive(Clone, Debug, Default)]
    struct TestEnv(HashMap<String, String>);

    impl EnvSource for TestEnv {
        fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    fn config_service(env: &[(&str, &str)]) -> CliConfigService<TestEnv> {
        CliConfigService::new(TestEnv(
            env.iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        ))
    }

    fn empty_service() -> CliConfigService<TestEnv> {
        config_service(&[])
    }

    #[test]
    fn resolved_relay_uses_fallback_account_for_wait_mode() {
        let wallet = WalletConfig::Trezor { account: 0 };
        let account = wallet.account_info(
            WalletRole::DestinationRelay,
            ChainArg::HyperEvm,
            address!("0000000000000000000000000000000000000003"),
        );
        let relay = ResolvedRelay::from_config(
            RelayConfig::WaitForRelayer {
                fallback: RelayFallbackConfig::SelfRelay { wallet },
            },
            account,
        );

        assert_eq!(
            WorkflowRelay::from(relay),
            WorkflowRelay::WaitForRelayer {
                fallback: WorkflowRelayFallback::SelfRelay {
                    submitter: account.address
                }
            }
        );
    }

    fn empty_args() -> BridgeArgs {
        BridgeArgs {
            config: None,
            from: None,
            to: None,
            amount: None,
            recipient: None,
            rpc: crate::config::RpcArgs::default(),
            wallet: None,
            trezor_account: None,
            relay_trezor_account: None,
            usdc: None,
            fast: None,
            max_fee_usdc: None,
            self_relay: None,
            receive_attempts: None,
            receive_interval_secs: None,
            dry_run: None,
            yes: false,
            output: None,
        }
    }

    fn sample_args() -> BridgeArgs {
        BridgeArgs {
            from: Some(ChainArg::Ethereum),
            to: Some(ChainArg::HyperEvm),
            amount: Some("1.25".to_owned()),
            rpc: crate::config::RpcArgs {
                ethereum_rpc: Some("https://ethereum.example".to_owned()),
                hyperevm_rpc: Some("https://hyperevm.example".to_owned()),
                ..Default::default()
            },
            wallet: Some(WalletKind::Trezor),
            trezor_account: Some(0),
            ..empty_args()
        }
    }

    fn testnet_args() -> BridgeArgs {
        BridgeArgs {
            from: Some(ChainArg::EthereumSepolia),
            to: Some(ChainArg::BaseSepolia),
            amount: Some("1.25".to_owned()),
            rpc: crate::config::RpcArgs {
                ethereum_sepolia_rpc: Some("https://ethereum-sepolia.example".to_owned()),
                base_sepolia_rpc: Some("https://base-sepolia.example".to_owned()),
                ..Default::default()
            },
            wallet: Some(WalletKind::Trezor),
            trezor_account: Some(0),
            ..empty_args()
        }
    }

    #[test]
    fn route_catalog_resolves_supported_route() {
        let route = supported_route_config();

        assert_eq!(route.cctp_route().source_chain(), NamedChain::Mainnet);
        assert_eq!(
            route.cctp_route().destination_chain(),
            NamedChain::Hyperliquid
        );
        assert_eq!(route.source_label(), "Ethereum mainnet");
        assert_eq!(route.destination_label(), "HyperEVM");
        assert_eq!(route.default_usdc(), MAINNET_USDC);
    }

    #[test]
    fn route_catalog_resolves_explicit_testnet_route() {
        let route = testnet_route_config();

        assert_eq!(route.cctp_route().source_chain(), NamedChain::Sepolia);
        assert_eq!(
            route.cctp_route().destination_chain(),
            NamedChain::BaseSepolia
        );
        assert_eq!(route.source_label(), "Ethereum Sepolia testnet");
        assert_eq!(route.destination_label(), "Base Sepolia testnet");
        assert_eq!(
            route.default_usdc(),
            address!("1c7D4B196Cb0C7B01d743Fbc6116a902379C7238")
        );
    }

    #[test]
    fn route_catalog_lists_supported_routes_on_rejection() {
        let error = ROUTE_CATALOG
            .resolve(ChainArg::HyperEvm, ChainArg::HyperEvm)
            .expect_err("unsupported route is invalid");
        let message = error.to_string();

        assert!(
            message.contains("unsupported route hyperevm -> hyperevm"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("supported routes: ethereum -> hyperevm"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("hyperevm -> ethereum"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains("ethereum-sepolia -> base-sepolia"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn fast_fee_resolution_uses_buffered_live_fee_without_manual_cap() {
        let amount = UsdcAmount::from_atomic(U256::from(1_000_000u64));
        let live_fee = TransferFee::new(1000, FeeBps::from_hundredths(100));

        let resolved = resolve_fast_transfer_fee(amount, live_fee, FastFeeCapRequest::Auto)
            .expect("fee resolution succeeds");

        assert_eq!(resolved.live_fee, live_fee);
        assert_eq!(resolved.live_fee_amount, U256::from(100u64));
        assert_eq!(resolved.max_fee, U256::from(120u64));
        assert_eq!(
            resolved.cap_source,
            FastFeeCapSource::LiveBuffered {
                buffer_percent: DEFAULT_FAST_FEE_BUFFER_PERCENT
            }
        );
    }

    #[test]
    fn fast_fee_resolution_preserves_sdk_overflow_errors() {
        let amount = UsdcAmount::from_atomic(U256::MAX);
        let resolve = |hundredths| {
            let fee = TransferFee::new(1000, FeeBps::from_hundredths(hundredths));
            resolve_fast_transfer_fee(amount, fee, FastFeeCapRequest::Auto)
                .expect_err("fees exceeding uint256 must fail before signing")
        };
        assert!(matches!(
            resolve(1_000_001).downcast_ref::<AmountError>(),
            Some(AmountError::FeeOverflow { .. })
        ));
        assert!(matches!(
            resolve(900_000).downcast_ref::<AmountError>(),
            Some(AmountError::FeeBufferOverflow { .. })
        ));
    }

    #[test]
    fn fast_fee_resolution_uses_valid_manual_cap() {
        let amount = UsdcAmount::from_atomic(U256::from(1_000_000u64));
        let live_fee = TransferFee::new(1000, FeeBps::from_hundredths(100));

        let resolved = resolve_fast_transfer_fee(
            amount,
            live_fee,
            FastFeeCapRequest::Manual(ManualFastFeeCap {
                amount: UsdcAmount::from_atomic(U256::from(150u64)),
                source: ConfigValueSource::CliFlag("--max-fee-usdc"),
            }),
        )
        .expect("fee resolution succeeds");

        assert_eq!(resolved.live_fee_amount, U256::from(100u64));
        assert_eq!(resolved.max_fee, U256::from(150u64));
        assert_eq!(resolved.cap_source, FastFeeCapSource::Manual);
    }

    #[test]
    fn fast_fee_resolution_rejects_manual_cap_below_live_fee() {
        let amount = UsdcAmount::from_atomic(U256::from(1_000_000u64));
        let live_fee = TransferFee::new(1000, FeeBps::from_hundredths(100));

        let error = resolve_fast_transfer_fee(
            amount,
            live_fee,
            FastFeeCapRequest::Manual(ManualFastFeeCap {
                amount: UsdcAmount::from_atomic(U256::from(99u64)),
                source: ConfigValueSource::CliFlag("--max-fee-usdc"),
            }),
        )
        .expect_err("below-fee cap is invalid");

        assert!(
            error.to_string().contains("below the current live"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn bridge_intent_captures_contracts_provider_checks_and_relay_account() {
        let mut args = sample_args();
        args.receive_attempts = Some(3);
        args.relay_trezor_account = Some(2);
        let config = empty_service().bridge_config(args).expect("valid config");
        let source_account = config.source_wallet.account_info(
            WalletRole::SourceBurn,
            config.route.from(),
            source_sender(),
        );
        let relay_account = config.relay.wallet().account_info(
            WalletRole::DestinationRelay,
            config.route.to(),
            address!("0000000000000000000000000000000000000004"),
        );
        let provider_validation = ProviderValidation::new(
            config.route,
            config.route.source_chain_id(),
            config.route.destination_chain_id(),
        )
        .expect("chain IDs match");
        let contracts = BridgeContracts {
            token_messenger: address!("0000000000000000000000000000000000000010"),
            message_transmitter: address!("0000000000000000000000000000000000000020"),
            destination_domain: DomainId::HyperEvm,
        };

        let intent = BridgeIntent::new(
            &config,
            source_account,
            recipient(),
            ResolvedRelay::from_config(config.relay, relay_account),
            provider_validation,
            contracts,
            ResolvedTransferMode::standard(),
        );

        assert_eq!(intent.route, config.route);
        assert_eq!(intent.source_account, source_account);
        assert_eq!(intent.recipient, recipient());
        assert_eq!(
            intent.amount,
            UsdcAmount::from_atomic(U256::from(1_250_000u64))
        );
        assert_eq!(intent.relay.account(), relay_account);
        let lines = SharedJsonLines::default();
        JsonReporter::new(lines.clone())
            .report_intent(&intent)
            .expect("valid relay intent serializes");
        let polling = config.receive_polling.resolve();
        assert_eq!(
            lines.json_values()[0]["data"]["relay_policy"]["receive_polling"],
            serde_json::json!({
                "max_attempts": 3,
                "poll_interval_secs": polling.poll_interval_secs(),
                "scheduled_sleep_secs": polling.total_timeout_secs(),
            })
        );
        assert_eq!(intent.provider_validation, provider_validation);
        assert_eq!(intent.contracts, contracts);
        assert_eq!(intent.transfer, ResolvedTransferMode::standard());
        assert_eq!(intent.provenance, config.provenance);
    }

    #[test]
    fn json_reporter_emits_machine_readable_intent_and_outcome_events() {
        let mut args = sample_args();
        args.trezor_account = Some(3);
        args.self_relay = Some(true);
        args.relay_trezor_account = Some(2);
        args.output = Some(OutputMode::Json);
        let config = empty_service().bridge_config(args).expect("valid config");
        let source_account = config.source_wallet.account_info(
            WalletRole::SourceBurn,
            config.route.from(),
            source_sender(),
        );
        let relay_account = config.relay.wallet().account_info(
            WalletRole::DestinationRelay,
            config.route.to(),
            address!("0000000000000000000000000000000000000004"),
        );
        let provider_validation = ProviderValidation::new(
            config.route,
            config.route.source_chain_id(),
            config.route.destination_chain_id(),
        )
        .expect("chain IDs match");
        let contracts = mock_contracts();
        let intent = BridgeIntent::new(
            &config,
            source_account,
            recipient(),
            ResolvedRelay::SelfRelay {
                account: relay_account,
            },
            provider_validation,
            contracts,
            ResolvedTransferMode::standard(),
        );
        let outcome = BridgeOutcome {
            source_sender: source_sender(),
            recipient: recipient(),
            token_messenger: contracts.token_messenger,
            destination_domain: contracts.destination_domain,
            approval: ApprovalOutcome::Sent {
                tx_hash: tx_hash(0x11),
            },
            burn_tx: tx_hash(0x22),
            attestation: AttestationOutcome {
                message_len: MOCK_MESSAGE.len(),
            },
            completion: CompletionOutcome::SelfRelayMinted {
                tx_hash: tx_hash(0x33),
            },
        };
        let lines = SharedJsonLines::default();
        let reporter = JsonReporter::new(lines.clone());

        reporter
            .report_intent(&intent)
            .expect("intent JSON event serializes");
        reporter
            .report_workflow_start()
            .expect("workflow JSON event serializes");
        reporter
            .report_burn(intent.route, outcome.burn_tx)
            .expect("submitted burn serializes");
        reporter
            .report_outcome(&outcome)
            .expect("outcome JSON event serializes");

        let events = lines.json_values();
        let source_address = source_sender().to_string();
        let recipient_address = recipient().to_string();
        let approval_tx = tx_hash(0x11).to_string();
        let burn_tx = tx_hash(0x22).to_string();
        let mint_tx = tx_hash(0x33).to_string();

        assert_eq!(events.len(), 4);
        assert_eq!(events[2]["event"], "burn_submitted");
        assert_eq!(events[2]["data"]["burn_tx"], burn_tx);
        assert_eq!(events[2]["data"]["route"]["source"]["chain_id"], 1);
        assert_eq!(events[0]["event"].as_str(), Some("bridge_intent"));
        assert_eq!(events[0]["data"]["signer"]["wallet"], "trezor account 3");
        assert_eq!(
            events[0]["data"]["relay_signer"]["wallet"],
            "trezor account 2"
        );
        assert_eq!(
            events[0]["data"]["signer"]["derivation_path"],
            "m/44'/60'/0'/0/3"
        );
        assert_eq!(
            events[0]["data"]["relay_signer"]["derivation_path"],
            "m/44'/60'/0'/0/2"
        );
        assert_eq!(
            events[0]["data"]["route"]["source"]["cli"].as_str(),
            Some("ethereum")
        );
        assert_eq!(
            events[0]["data"]["route"]["source"]["chain"].as_str(),
            Some("mainnet")
        );
        assert_eq!(
            events[0]["data"]["route"]["source"]["chain_id"].as_u64(),
            Some(1)
        );
        assert_eq!(
            events[0]["data"]["route"]["destination"]["cli"].as_str(),
            Some("hyperevm")
        );
        assert_eq!(
            events[0]["data"]["route"]["destination"]["chain"].as_str(),
            Some("hyperliquid")
        );
        assert_eq!(
            events[0]["data"]["route"]["destination"]["chain_id"].as_u64(),
            Some(999)
        );
        assert_eq!(
            events[0]["data"]["signer"]["address"].as_str(),
            Some(source_address.as_str())
        );
        assert_eq!(
            events[0]["data"]["signer"]["chain"]["chain"].as_str(),
            Some("mainnet")
        );
        assert_eq!(
            events[0]["data"]["signer"]["chain"]["chain_id"].as_u64(),
            Some(1)
        );
        assert_eq!(
            events[0]["data"]["recipient"].as_str(),
            Some(recipient_address.as_str())
        );
        assert_eq!(
            events[0]["data"]["provider_checks"]["source"]["expected"]["chain"].as_str(),
            Some("mainnet")
        );
        assert_eq!(
            events[0]["data"]["provider_checks"]["source"]["expected"]["chain_id"].as_u64(),
            Some(1)
        );
        assert_eq!(
            events[0]["data"]["contracts"]["destination_domain"]["domain_id"].as_u64(),
            Some(19)
        );
        assert_eq!(events[0]["data"]["amount"]["usdc"].as_str(), Some("1.25"));
        assert_eq!(
            events[0]["data"]["amount"]["atomic"].as_str(),
            Some("1250000")
        );
        assert_eq!(events[0]["data"]["mode"]["mode"].as_str(), Some("standard"));
        assert_eq!(
            events[0]["data"]["relay_policy"]["mode"].as_str(),
            Some("self_relay")
        );
        assert_eq!(
            events[0]["data"]["relay_policy"]["policy"].as_str(),
            Some("self-relay on destination chain")
        );
        assert_eq!(
            events[0]["data"]["relay_policy"]["destination_provider"].as_str(),
            Some("self_relay_signer")
        );
        assert!(events[0]["data"]["relay_policy"]["fallback"].is_null());
        assert!(
            events[0]["data"]["relay_policy"]
                .get("receive_polling")
                .is_none()
        );
        assert_eq!(
            events[0]["data"]["provenance"]["output"].as_str(),
            Some("CLI flag --output")
        );
        assert_eq!(events[1]["event"].as_str(), Some("workflow_start"));
        assert_eq!(events[3]["event"].as_str(), Some("bridge_outcome"));
        assert_eq!(events[3]["data"]["status"].as_str(), Some("complete"));
        assert_eq!(
            events[3]["data"]["destination_domain"]["domain_id"].as_u64(),
            Some(19)
        );
        assert_eq!(
            events[3]["data"]["approval"]["status"].as_str(),
            Some("confirmed")
        );
        assert_eq!(
            events[3]["data"]["transactions"]["approval"].as_str(),
            Some(approval_tx.as_str())
        );
        assert_eq!(
            events[3]["data"]["transactions"]["burn"].as_str(),
            Some(burn_tx.as_str())
        );
        assert_eq!(
            events[3]["data"]["transactions"]["mint"].as_str(),
            Some(mint_tx.as_str())
        );
        assert_eq!(
            events[3]["data"]["completion"]["status"].as_str(),
            Some("self_relay_minted")
        );
    }

    #[test]
    fn confirmation_input_requires_exact_confirm_token() {
        validate_confirmation_input("CONFIRM\n").expect("CONFIRM is accepted");

        for input in ["", "confirm\n"] {
            assert!(matches!(
                validate_confirmation_input(input),
                Err(ConfirmationError::NotConfirmed)
            ));
        }
    }

    #[tokio::test]
    async fn bridge_app_dry_run_reports_intent_without_approval_or_workflow() {
        let calls = SharedCalls::default();
        let mut args = sample_args();
        args.dry_run = Some(true);
        let config = empty_service().bridge_config(args).expect("valid config");
        let app = mock_bridge_app(calls.clone());

        let result = app.run(config).await.expect("dry run succeeds");

        assert_eq!(result, BridgeRunResult::DryRun);
        assert_eq!(
            calls.entries(),
            vec![
                "read_only_providers",
                "validate_providers",
                "source_signer",
                "relay_signer",
                "bridge_providers",
                "bridge_standard",
                "resolve_fee",
                "bridge_standard",
                "contracts",
                "report_intent",
                "report_dry_run_complete"
            ]
        );
    }

    #[tokio::test]
    async fn interrupted_burn_report_retains_recovery_command() -> Result<()> {
        let calls = SharedCalls::default();
        let mut app = mock_bridge_app(calls.clone());
        app.reporter.interrupt_after_burn = true;
        let error = app
            .run(empty_service().bridge_config(sample_args())?)
            .await
            .expect_err("interrupted output stops the workflow after submission");
        let burn = tx_hash(0x22);
        assert!(error.to_string().contains(&format!(
            "cctp status --from ethereum --to hyperevm --burn-tx {burn}"
        )));
        assert_eq!(calls.entries().last(), Some(&"report_burn"));
        Ok(())
    }

    #[tokio::test]
    async fn bridge_app_executes_successful_workflow_with_injected_services() -> Result<()> {
        let calls = SharedCalls::default();
        let config = empty_service()
            .bridge_config(sample_args())
            .expect("valid config");
        let app = mock_bridge_app(calls.clone());

        let result = app.run(config).await.expect("bridge succeeds");

        let BridgeRunResult::Executed(outcome) = result else {
            bail!("expected executed bridge result");
        };
        assert_eq!(
            outcome.approval,
            ApprovalOutcome::Skipped {
                allowance: U256::MAX
            }
        );
        assert_eq!(outcome.burn_tx, tx_hash(0x22));
        assert_eq!(outcome.completion, CompletionOutcome::RelayerCompleted);
        assert_eq!(
            calls.entries(),
            vec![
                "read_only_providers",
                "validate_providers",
                "source_signer",
                "relay_signer",
                "bridge_providers",
                "bridge_standard",
                "resolve_fee",
                "bridge_standard",
                "contracts",
                "report_intent",
                "confirm",
                "report_workflow_start",
                "runtime",
                "report_burn",
                "attestation",
                "relay_wait",
                "report_outcome"
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn bridge_app_rejects_testnet_rpc_mismatch_before_wallet_initialization() {
        let calls = SharedCalls::default();
        let config = empty_service()
            .bridge_config(testnet_args())
            .expect("valid testnet config");
        let app = mock_bridge_app_with_provider_chain_ids(calls.clone(), 1, 84_532);

        let error = app
            .run(config)
            .await
            .expect_err("testnet route with mainnet source RPC is invalid");
        let message = error.to_string();

        assert!(
            message.contains("source RPC"),
            "unexpected error: {message}"
        );
        assert_eq!(
            calls.entries(),
            vec!["read_only_providers", "validate_providers"]
        );
    }

    #[derive(Clone, Debug)]
    struct SharedCalls(Rc<RefCell<Vec<&'static str>>>);

    impl Default for SharedCalls {
        fn default() -> Self {
            Self(Rc::new(RefCell::new(Vec::new())))
        }
    }

    impl SharedCalls {
        fn push(&self, label: &'static str) {
            self.0.borrow_mut().push(label);
        }

        fn entries(&self) -> Vec<&'static str> {
            self.0.borrow().clone()
        }
    }

    #[derive(Clone, Debug, Default)]
    struct SharedJsonLines(Rc<RefCell<Vec<String>>>);

    impl SharedJsonLines {
        fn json_values(&self) -> Vec<serde_json::Value> {
            self.0
                .borrow()
                .iter()
                .map(|line| {
                    serde_json::from_str(line)
                        .expect("JSON reporter should emit one valid JSON object per line")
                })
                .collect()
        }
    }

    impl JsonReportSink for SharedJsonLines {
        fn write_json<T>(&self, event: &T) -> Result<()>
        where
            T: serde::Serialize,
        {
            let line =
                serde_json::to_string(event).wrap_err("failed to serialize JSON test line")?;
            self.0.borrow_mut().push(line);
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct MockSigner;

    #[derive(Clone, Debug)]
    struct MockWalletService {
        calls: SharedCalls,
    }

    #[async_trait(?Send)]
    impl WalletService for MockWalletService {
        type SourceSigner = MockSigner;
        type RelaySigner = MockSigner;

        async fn source_signer(
            &self,
            config: &BridgeConfig,
        ) -> Result<SourceSignerRuntime<Self::SourceSigner>> {
            self.calls.push("source_signer");
            Ok(SourceSignerRuntime {
                signer: MockSigner,
                account: config.source_wallet.account_info(
                    WalletRole::SourceBurn,
                    config.route.from(),
                    source_sender(),
                ),
            })
        }

        async fn relay_signer(
            &self,
            config: &BridgeConfig,
        ) -> Result<RelaySignerRuntime<Self::RelaySigner>> {
            self.calls.push("relay_signer");
            let wallet = config.relay.wallet();

            Ok(RelaySignerRuntime {
                signer: MockSigner,
                account: wallet.account_info(
                    WalletRole::DestinationRelay,
                    config.route.to(),
                    address!("0000000000000000000000000000000000000003"),
                ),
            })
        }
    }

    #[derive(Clone, Debug)]
    struct MockProviderService {
        calls: SharedCalls,
    }

    struct MockProviders;

    struct MockBridge {
        transfer_mode: TransferMode,
    }

    impl ProviderService<MockWalletService> for MockProviderService {
        type Providers = MockProviders;
        type Bridge = MockBridge;
        type Runtime = MockBridgeRuntime;

        fn read_only_providers(&self, _config: &BridgeConfig) -> Self::Providers {
            self.calls.push("read_only_providers");
            MockProviders
        }

        fn bridge_providers(
            &self,
            _config: &BridgeConfig,
            _source_signer: MockSigner,
            _relay_signer: RelaySignerRuntime<MockSigner>,
        ) -> Self::Providers {
            self.calls.push("bridge_providers");
            MockProviders
        }

        fn bridge(
            &self,
            _config: &BridgeConfig,
            _providers: &Self::Providers,
            _recipient: Address,
            transfer_mode: TransferMode,
        ) -> Self::Bridge {
            if transfer_mode.is_fast() {
                self.calls.push("bridge_fast");
            } else {
                self.calls.push("bridge_standard");
            }
            MockBridge { transfer_mode }
        }

        fn contracts(&self, _bridge: &Self::Bridge) -> Result<BridgeContracts> {
            self.calls.push("contracts");
            Ok(mock_contracts())
        }

        fn runtime(&self, _bridge: Self::Bridge, _providers: Self::Providers) -> Self::Runtime {
            self.calls.push("runtime");
            MockBridgeRuntime {
                allowance: U256::MAX,
                ..Default::default()
            }
        }
    }

    #[derive(Clone, Debug)]
    struct MockProviderValidationService {
        calls: SharedCalls,
        source_chain_id: Option<u64>,
        destination_chain_id: Option<u64>,
    }

    #[async_trait(?Send)]
    impl ProviderValidationService<MockProviders> for MockProviderValidationService {
        async fn validate(
            &self,
            config: &BridgeConfig,
            _providers: &MockProviders,
        ) -> Result<ProviderValidation> {
            self.calls.push("validate_providers");
            ProviderValidation::new(
                config.route,
                self.source_chain_id
                    .unwrap_or_else(|| config.route.source_chain_id()),
                self.destination_chain_id
                    .unwrap_or_else(|| config.route.destination_chain_id()),
            )
        }
    }

    #[derive(Clone, Debug)]
    struct MockFeeResolutionService {
        calls: SharedCalls,
    }

    #[async_trait(?Send)]
    impl FeeResolutionService<MockBridge> for MockFeeResolutionService {
        async fn resolve(
            &self,
            bridge: &MockBridge,
            _config: &BridgeConfig,
        ) -> Result<ResolvedTransferMode> {
            self.calls.push("resolve_fee");
            assert!(
                !bridge.transfer_mode.is_fast(),
                "fee resolution bridge should use standard mode"
            );
            Ok(ResolvedTransferMode::standard())
        }
    }

    #[derive(Clone, Debug)]
    struct MockApprovalService {
        calls: SharedCalls,
    }

    impl IntentApprovalService for MockApprovalService {
        fn confirm(&self, _intent: Confirmation) -> Result<(), ConfirmationError> {
            self.calls.push("confirm");
            Ok(())
        }
    }

    #[derive(Clone, Debug)]
    struct MockReporter {
        calls: SharedCalls,
        interrupt_after_burn: bool,
    }

    impl Reporter for MockReporter {
        fn report_burn(&self, _route: RouteConfig, _burn: TxHash) -> Result<()> {
            self.calls.push("report_burn");
            if self.interrupt_after_burn {
                bail!("output interrupted");
            }
            Ok(())
        }

        fn report_progress(
            &self,
            _intent: &BridgeIntent,
            _burn: TxHash,
            progress: BridgeProgress,
        ) -> Result<()> {
            self.calls.push(match progress {
                BridgeProgress::AwaitingAttestation => "attestation",
                BridgeProgress::WaitingForRelayer => "relay_wait",
                _ => "mint_progress",
            });
            Ok(())
        }

        fn report_intent(&self, _intent: &BridgeIntent) -> Result<()> {
            self.calls.push("report_intent");
            Ok(())
        }

        fn report_dry_run_complete(&self) -> Result<()> {
            self.calls.push("report_dry_run_complete");
            Ok(())
        }

        fn report_workflow_start(&self) -> Result<()> {
            self.calls.push("report_workflow_start");
            Ok(())
        }

        fn report_outcome(&self, _outcome: &BridgeOutcome) -> Result<()> {
            self.calls.push("report_outcome");
            Ok(())
        }
    }

    fn mock_bridge_app(
        calls: SharedCalls,
    ) -> BridgeApp<
        MockWalletService,
        MockProviderService,
        MockProviderValidationService,
        MockFeeResolutionService,
        MockApprovalService,
        MockReporter,
    > {
        mock_bridge_app_with_provider_validation(
            calls,
            MockProviderValidationService {
                calls: SharedCalls::default(),
                source_chain_id: None,
                destination_chain_id: None,
            },
        )
    }

    fn mock_bridge_app_with_provider_chain_ids(
        calls: SharedCalls,
        source_chain_id: u64,
        destination_chain_id: u64,
    ) -> BridgeApp<
        MockWalletService,
        MockProviderService,
        MockProviderValidationService,
        MockFeeResolutionService,
        MockApprovalService,
        MockReporter,
    > {
        mock_bridge_app_with_provider_validation(
            calls.clone(),
            MockProviderValidationService {
                calls,
                source_chain_id: Some(source_chain_id),
                destination_chain_id: Some(destination_chain_id),
            },
        )
    }

    fn mock_bridge_app_with_provider_validation(
        calls: SharedCalls,
        provider_validation_service: MockProviderValidationService,
    ) -> BridgeApp<
        MockWalletService,
        MockProviderService,
        MockProviderValidationService,
        MockFeeResolutionService,
        MockApprovalService,
        MockReporter,
    > {
        let provider_validation_service = MockProviderValidationService {
            calls: calls.clone(),
            ..provider_validation_service
        };

        BridgeApp::new(
            MockWalletService {
                calls: calls.clone(),
            },
            MockProviderService {
                calls: calls.clone(),
            },
            provider_validation_service,
            MockFeeResolutionService {
                calls: calls.clone(),
            },
            MockApprovalService {
                calls: calls.clone(),
            },
            MockReporter {
                calls,
                interrupt_after_burn: false,
            },
        )
    }

    fn mock_contracts() -> BridgeContracts {
        BridgeContracts {
            token_messenger: address!("0000000000000000000000000000000000000010"),
            message_transmitter: address!("0000000000000000000000000000000000000020"),
            destination_domain: DomainId::HyperEvm,
        }
    }

    fn relay_intent(mut args: BridgeArgs) -> Result<BridgeIntent> {
        args.from = Some(ChainArg::HyperEvm);
        args.to = Some(ChainArg::Ethereum);
        args.relay_trezor_account = Some(3);
        let config = empty_service().bridge_config(args)?;
        let route = config.route;
        let payer = config.relay.wallet().account_info(
            WalletRole::DestinationRelay,
            route.to(),
            Address::repeat_byte(3),
        );
        Ok(BridgeIntent::new(
            &config,
            config.source_wallet.account_info(
                WalletRole::SourceBurn,
                route.from(),
                source_sender(),
            ),
            recipient(),
            ResolvedRelay::from_config(config.relay, payer),
            ProviderValidation::new(route, 999, 1)?,
            BridgeContracts {
                destination_domain: DomainId::Ethereum,
                ..mock_contracts()
            },
            ResolvedTransferMode::standard(),
        ))
    }

    #[test]
    fn single_check_never_promises_another_read() -> Result<()> {
        let mut args = sample_args();
        args.receive_attempts = Some(1);
        args.receive_interval_secs = Some(12);
        let intent = relay_intent(args)?;
        let mut output = Vec::new();
        reporter::write_progress(
            &mut output,
            &intent,
            tx_hash(0x22),
            BridgeProgress::WaitingForRelayer,
        )?;
        let text = String::from_utf8(output)?;
        assert!(text.contains("one check followed by a 12 s wait"));
        assert!(!text.contains("next check"));
        Ok(())
    }

    #[test]
    fn relay_wait_reports_schedule_and_safe_recovery_for_the_actual_route() -> Result<()> {
        let intent = relay_intent(sample_args())?;
        let hash = tx_hash(0x22);
        let mut output = Vec::new();
        let lines = SharedJsonLines::default();
        let json = JsonReporter::new(lines.clone());
        json.report_intent(&intent)?;
        for stage in [
            BridgeProgress::AwaitingAttestation,
            BridgeProgress::WaitingForRelayer,
            BridgeProgress::MintSubmitted {
                mint_tx: tx_hash(0x33),
            },
        ] {
            reporter::write_progress(&mut output, &intent, hash, stage)?;
            json.report_progress(&intent, hash, stage)?;
        }
        let text = String::from_utf8(output)?;
        assert!(text.contains("Waiting for Circle attestation"));
        assert!(text.contains("60 checks, 5 s interval"));
        assert!(text.contains("5 min of scheduled waits plus RPC time"));
        assert!(text.contains("next check starts 5 s"));
        assert!(text.contains("Do not repeat the burn"));
        assert!(text.contains("ready_to_mint"));
        assert!(text.contains("Stop the waiting process first"));
        assert!(text.contains("Do not retry while pending"));
        assert!(!text.contains(".example"));
        let commands: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with("cctp "))
            .collect();
        assert_eq!(
            commands,
            [
                format!("cctp status --from hyperevm --to ethereum --burn-tx {hash}"),
                format!(
                    "cctp recover --from hyperevm --to ethereum --burn-tx {hash} --relay-trezor-account 3"
                ),
            ]
        );
        for command in commands {
            let _parsed = Cli::try_parse_from(command.split_whitespace())?;
        }
        let events = lines.json_values();
        assert_eq!(
            events[0]["data"]["relay_policy"]["receive_polling"],
            serde_json::json!({
                "max_attempts": 60, "poll_interval_secs": 5, "scheduled_sleep_secs": 300
            })
        );
        assert_eq!(events[1]["data"]["stage"], "awaiting_attestation");
        assert_eq!(events[2]["event"], "bridge_progress");
        assert_eq!(events[2]["data"]["stage"], "waiting_for_relayer");
        assert_eq!(events[2]["data"]["burn_tx"], hash.to_string());
        assert_eq!(events[3]["data"]["mint_tx"], tx_hash(0x33).to_string());
        Ok(())
    }

    #[tokio::test]
    async fn workflow_prefers_relayer_before_fallback() {
        let allowance = U256::from(2_000_000u64);
        let relay_submitter = address!("0000000000000000000000000000000000000003");
        let runtime = MockBridgeRuntime {
            allowance,
            ..Default::default()
        };
        let mut workflow = mock_relayer_workflow(relay_submitter, runtime);

        let burn = workflow
            .submit_burn()
            .await
            .expect("mock burn is submitted");
        assert_eq!(workflow.runtime.calls, ["get_allowance", "burn"]);
        let (outcome, progress) = complete_with_progress(&mut workflow, burn).await;
        let outcome = outcome.expect("mock workflow completes");
        use BridgeProgress::*;
        assert_eq!(progress, [AwaitingAttestation, WaitingForRelayer]);

        assert_eq!(outcome.approval, ApprovalOutcome::Skipped { allowance });
        assert_eq!(outcome.burn_tx, tx_hash(0x22));
        assert_eq!(
            outcome.attestation,
            AttestationOutcome {
                message_len: MOCK_MESSAGE.len()
            }
        );
        assert_eq!(outcome.completion, CompletionOutcome::RelayerCompleted);
        assert_eq!(
            workflow.runtime.calls,
            vec![
                "get_allowance",
                "burn",
                "wait_source_receipt",
                "get_attestation",
                "wait_for_receive"
            ]
        );
        assert_eq!(workflow.runtime.last_mint_from, None);
    }

    #[tokio::test]
    async fn receipt_errors_stop_before_fallback() {
        for error in [
            CctpError::UnexpectedNonceStatus {
                status: U256::from(2),
            },
            CctpError::Rpc(alloy::transports::RpcError::local_usage_str(
                "receipt RPC failed",
            )),
        ] {
            let cause = error.to_string();
            let runtime = MockBridgeRuntime {
                receive_result: Err(error),
                ..Default::default()
            };
            let mut workflow = mock_relayer_workflow(source_sender(), runtime);
            let burn = workflow
                .submit_burn()
                .await
                .expect("mock burn is submitted");
            let (result, progress) = complete_with_progress(&mut workflow, burn).await;
            let err = result.expect_err("a failed read must stop the workflow");
            assert_eq!(
                err.downcast_ref::<CctpError>()
                    .expect("SDK cause is preserved")
                    .to_string(),
                cause
            );
            assert!(err.to_string().contains("destination receipt check failed"));
            use BridgeProgress::*;
            assert_eq!(
                progress,
                [AwaitingAttestation, WaitingForRelayer, RelayCheckFailed]
            );
            assert_eq!(workflow.runtime.calls.last(), Some(&"wait_for_receive"));
            assert_eq!(workflow.runtime.last_mint_from, None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn workflow_falls_back_to_self_relay_when_relayer_wait_expires() {
        let relay_submitter = address!("0000000000000000000000000000000000000003");
        let runtime = MockBridgeRuntime {
            receive_result: Err(CctpError::ReceiveTimeout),
            mint_result: MintResult::Minted(tx_hash(0x33)),
            ..Default::default()
        };
        let mut workflow = mock_relayer_workflow(relay_submitter, runtime);

        let burn = workflow
            .submit_burn()
            .await
            .expect("mock burn is submitted");
        workflow.config.receive_polling = ReceiptPolling::Default;
        let started = tokio::time::Instant::now();
        let mut progress = Vec::new();
        let outcome = workflow
            .complete(burn, |event| {
                if event == BridgeProgress::WaitingForRelayer {
                    assert_eq!(started.elapsed(), Duration::ZERO);
                }
                progress.push(event);
                Ok(())
            })
            .await
            .expect("workflow succeeds");
        assert_eq!(started.elapsed(), Duration::from_secs(300));
        use BridgeProgress::*;
        assert_eq!(
            progress,
            [
                AwaitingAttestation,
                WaitingForRelayer,
                RelayWaitExpired,
                PreparingMint,
                MintSubmitted {
                    mint_tx: tx_hash(0x33)
                }
            ]
        );

        assert_eq!(
            outcome.completion,
            CompletionOutcome::FallbackSelfRelayMinted {
                tx_hash: tx_hash(0x33)
            }
        );
        assert_eq!(
            workflow.runtime.calls,
            vec![
                "get_allowance",
                "burn",
                "wait_source_receipt",
                "get_attestation",
                "wait_for_receive",
                "mint_if_needed",
                "wait_destination_receipt"
            ]
        );
        assert_eq!(workflow.runtime.last_mint_from, Some(relay_submitter));
    }

    #[tokio::test(start_paused = true)]
    async fn unconfirmed_fallback_retains_the_mint_hash_without_resubmitting() {
        let mint = tx_hash(0x33);
        let runtime = MockBridgeRuntime {
            receive_result: Err(CctpError::ReceiveTimeout),
            mint_result: MintResult::Minted(mint),
            confirmation: Err(eyre!("pending receipt")),
            ..Default::default()
        };
        let mut workflow = mock_relayer_workflow(source_sender(), runtime);
        let burn = workflow
            .submit_burn()
            .await
            .expect("mock burn is submitted");
        let (result, progress) = complete_with_progress(&mut workflow, burn).await;
        let err = result.expect_err("a pending mint is not completion");
        assert!(err.to_string().contains(&mint.to_string()));
        assert_eq!(
            progress.last(),
            Some(&BridgeProgress::MintSubmitted { mint_tx: mint })
        );
        assert_eq!(err.root_cause().to_string(), "pending receipt");
        for action in ["burn", "mint_if_needed", "wait_destination_receipt"] {
            assert_eq!(
                workflow
                    .runtime
                    .calls
                    .iter()
                    .filter(|&&call| call == action)
                    .count(),
                1,
                "{action}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn fallback_recognizes_a_relayer_winning_after_timeout() {
        let runtime = MockBridgeRuntime {
            receive_result: Err(CctpError::ReceiveTimeout),
            mint_result: MintResult::AlreadyRelayed,
            ..Default::default()
        };
        let mut workflow = mock_relayer_workflow(source_sender(), runtime);
        let burn = workflow
            .submit_burn()
            .await
            .expect("mock burn is submitted");
        let (outcome, progress) = complete_with_progress(&mut workflow, burn).await;
        let outcome = outcome.expect("the external relay completed");
        use BridgeProgress::*;
        assert_eq!(
            progress,
            [
                AwaitingAttestation,
                WaitingForRelayer,
                RelayWaitExpired,
                PreparingMint
            ]
        );
        assert_eq!(
            outcome.completion,
            CompletionOutcome::FallbackSelfRelayAlreadyCompleted
        );
        assert_eq!(workflow.runtime.calls.last(), Some(&"mint_if_needed"));
        assert!(!workflow.runtime.calls.contains(&"wait_destination_receipt"));
    }

    #[tokio::test]
    async fn workflow_self_relays_with_distinct_relay_submitter() {
        let relay_submitter = address!("0000000000000000000000000000000000000003");
        let runtime = MockBridgeRuntime {
            allowance: U256::ZERO,
            mint_result: MintResult::Minted(tx_hash(0x33)),
            ..Default::default()
        };
        let mut workflow = mock_workflow(
            WorkflowRelay::SelfRelay {
                submitter: relay_submitter,
            },
            runtime,
        );

        let burn = workflow
            .submit_burn()
            .await
            .expect("mock burn is submitted");
        let (outcome, progress) = complete_with_progress(&mut workflow, burn).await;
        let outcome = outcome.expect("mock workflow completes");
        use BridgeProgress::*;
        assert_eq!(
            progress,
            [
                AwaitingAttestation,
                PreparingMint,
                MintSubmitted {
                    mint_tx: tx_hash(0x33)
                }
            ]
        );

        assert_eq!(
            outcome.approval,
            ApprovalOutcome::Sent {
                tx_hash: tx_hash(0x11)
            }
        );
        assert_eq!(
            outcome.completion,
            CompletionOutcome::SelfRelayMinted {
                tx_hash: tx_hash(0x33)
            }
        );
        assert_eq!(
            workflow.runtime.calls,
            vec![
                "get_allowance",
                "approve",
                "wait_source_receipt",
                "burn",
                "wait_source_receipt",
                "get_attestation",
                "mint_if_needed",
                "wait_destination_receipt"
            ]
        );
        assert_eq!(workflow.runtime.last_mint_from, Some(relay_submitter));
    }

    const MOCK_MESSAGE: &[u8] = &[0xaa, 0xbb, 0xcc];

    fn source_sender() -> Address {
        address!("0000000000000000000000000000000000000001")
    }

    fn recipient() -> Address {
        address!("0000000000000000000000000000000000000002")
    }

    fn tx_hash(byte: u8) -> TxHash {
        TxHash::from([byte; 32])
    }

    fn supported_route_config() -> RouteConfig {
        ROUTE_CATALOG
            .resolve(ChainArg::Ethereum, ChainArg::HyperEvm)
            .expect("supported route")
    }

    fn testnet_route_config() -> RouteConfig {
        ROUTE_CATALOG
            .resolve(ChainArg::EthereumSepolia, ChainArg::BaseSepolia)
            .expect("supported testnet route")
    }

    async fn complete_with_progress(
        workflow: &mut BridgeWorkflow<MockBridgeRuntime>,
        burn: SubmittedBurn,
    ) -> (Result<BridgeOutcome>, Vec<BridgeProgress>) {
        let mut progress = Vec::new();
        let outcome = workflow
            .complete(burn, |event| {
                progress.push(event);
                Ok(())
            })
            .await;
        (outcome, progress)
    }

    fn mock_relayer_workflow(
        submitter: Address,
        runtime: MockBridgeRuntime,
    ) -> BridgeWorkflow<MockBridgeRuntime> {
        mock_workflow(
            WorkflowRelay::WaitForRelayer {
                fallback: WorkflowRelayFallback::SelfRelay { submitter },
            },
            runtime,
        )
    }

    fn mock_workflow(
        relay: WorkflowRelay,
        runtime: MockBridgeRuntime,
    ) -> BridgeWorkflow<MockBridgeRuntime> {
        BridgeWorkflow::new(
            BridgeWorkflowConfig {
                amount: UsdcAmount::from_atomic(U256::from(1_000_000u64)),
                usdc: MAINNET_USDC,
                transfer_mode: TransferMode::Standard,
                relay,
                receive_polling: ReceiptPolling::Custom(
                    PollingConfig::try_new(1, 1)
                        .expect("one attempt with a one-second interval is valid"),
                ),
            },
            runtime,
            source_sender(),
            recipient(),
        )
    }

    struct MockBridgeRuntime {
        allowance: U256,
        approve_tx: TxHash,
        burn_tx: TxHash,
        message: Vec<u8>,
        attestation: AttestationBytes,
        mint_result: MintResult,
        receive_result: cctp_rs::Result<()>,
        confirmation: Result<()>,
        calls: Vec<&'static str>,
        last_mint_from: Option<Address>,
    }

    impl Default for MockBridgeRuntime {
        fn default() -> Self {
            Self {
                allowance: U256::MAX,
                approve_tx: tx_hash(0x11),
                burn_tx: tx_hash(0x22),
                message: MOCK_MESSAGE.to_vec(),
                attestation: vec![0xdd],
                mint_result: MintResult::AlreadyRelayed,
                receive_result: Ok(()),
                confirmation: Ok(()),
                calls: Vec::new(),
                last_mint_from: None,
            }
        }
    }

    #[async_trait(?Send)]
    impl BridgeRuntime for MockBridgeRuntime {
        fn token_messenger_v2_contract(&self) -> Result<Address> {
            Ok(address!("0000000000000000000000000000000000000010"))
        }

        fn destination_domain_id(&self) -> Result<DomainId> {
            Ok(DomainId::HyperEvm)
        }

        async fn get_allowance(&mut self, _token: Address, _owner: Address) -> Result<U256> {
            self.calls.push("get_allowance");
            Ok(self.allowance)
        }

        async fn approve(
            &mut self,
            _token: Address,
            _owner: Address,
            _amount: U256,
        ) -> Result<TxHash> {
            self.calls.push("approve");
            Ok(self.approve_tx)
        }

        async fn burn(
            &mut self,
            _amount: U256,
            _burn_sender: Address,
            _token: Address,
        ) -> Result<TxHash> {
            self.calls.push("burn");
            Ok(self.burn_tx)
        }

        async fn get_attestation(
            &mut self,
            _burn_tx: TxHash,
            _polling_config: PollingConfig,
        ) -> Result<(Vec<u8>, AttestationBytes)> {
            self.calls.push("get_attestation");
            Ok((self.message.clone(), self.attestation.clone()))
        }

        async fn wait_for_receive(
            &mut self,
            _message: &[u8],
            polling: ReceiptPolling,
        ) -> cctp_rs::Result<()> {
            self.calls.push("wait_for_receive");
            if matches!(self.receive_result, Err(CctpError::ReceiveTimeout)) {
                sleep(Duration::from_secs(polling.resolve().total_timeout_secs())).await;
            }
            std::mem::replace(&mut self.receive_result, Ok(()))
        }

        async fn mint_if_needed(
            &mut self,
            _message: Vec<u8>,
            _attestation: AttestationBytes,
            from: Address,
        ) -> Result<MintResult> {
            self.calls.push("mint_if_needed");
            self.last_mint_from = Some(from);
            Ok(self.mint_result.clone())
        }

        async fn wait_source_receipt(
            &mut self,
            _tx_hash: TxHash,
            _label: &str,
            _max_attempts: u32,
            _interval: Duration,
        ) -> Result<()> {
            self.calls.push("wait_source_receipt");
            Ok(())
        }

        async fn wait_destination_receipt(
            &mut self,
            _tx_hash: TxHash,
            _label: &str,
            _max_attempts: u32,
            _interval: Duration,
        ) -> Result<()> {
            self.calls.push("wait_destination_receipt");
            std::mem::replace(&mut self.confirmation, Ok(()))
        }
    }
}
