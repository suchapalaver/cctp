use std::io::{self, Write};

use alloy::primitives::{Address, TxHash, U256};
use cctp_rs::{CctpV2, DomainId, FeeBps, PollingConfig, UsdcAmount};
use eyre::{Result, WrapErr};
use serde::{Serialize, Serializer, ser::SerializeStruct};

use crate::chain::ChainArg;
use crate::config::{
    BridgeConfig, BridgeConfigProvenance, BridgeRunMode, ConfigValueSource, MaxFeeProvenance,
    OutputMode, RecipientProvenance, RelayMode, RelayWalletProvenance, RouteConfigProvenance,
    RpcEndpointProvenance,
};
use crate::provider::{BridgeContracts, ProviderChainCheck, ProviderValidation};
use crate::recovery::Progress;
use crate::routes::RouteConfig;
use crate::wallet::{ResolvedRelay, WalletAccount, WalletConfig};
use crate::{
    ApprovalOutcome, BridgeOutcome, BridgeProgress, CompletionOutcome, FastFeeCapSource,
    ResolvedTransferMode, mode_label,
};

#[derive(Clone, Debug)]
pub(crate) struct BridgeIntent {
    pub(crate) route: RouteConfig,
    pub(crate) source_account: WalletAccount,
    pub(crate) recipient: Address,
    pub(crate) usdc: Address,
    pub(crate) amount: UsdcAmount,
    pub(crate) transfer: ResolvedTransferMode,
    pub(crate) relay: ResolvedRelay,
    receive_polling: ReceiptSchedule,
    pub(crate) provider_validation: ProviderValidation,
    pub(crate) contracts: BridgeContracts,
    pub(crate) provenance: BridgeConfigProvenance,
}

impl BridgeIntent {
    pub(crate) fn new(
        config: &BridgeConfig,
        source_account: WalletAccount,
        recipient: Address,
        relay: ResolvedRelay,
        provider_validation: ProviderValidation,
        contracts: BridgeContracts,
        transfer: ResolvedTransferMode,
    ) -> Self {
        let polling = config.receive_polling.resolve();
        Self {
            route: config.route,
            source_account,
            recipient,
            usdc: config.usdc,
            amount: config.amount,
            transfer,
            relay,
            receive_polling: ReceiptSchedule {
                polling,
                scheduled_sleep_secs: polling.total_timeout_secs(),
            },
            provider_validation,
            contracts,
            provenance: config.provenance.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum ConfiguredReporter {
    Human(HumanReporter),
    Json(JsonReporter),
}

impl ConfiguredReporter {
    pub(crate) fn from_output_mode(output: OutputMode) -> Self {
        match output {
            OutputMode::Human => Self::Human(HumanReporter),
            OutputMode::Json => Self::Json(JsonReporter::stdout()),
        }
    }
}

impl Reporter for ConfiguredReporter {
    fn report_burn(&self, route: RouteConfig, burn_tx: TxHash) -> Result<()> {
        match self {
            Self::Human(reporter) => reporter.report_burn(route, burn_tx),
            Self::Json(reporter) => reporter.report_burn(route, burn_tx),
        }
    }

    fn report_progress(
        &self,
        intent: &BridgeIntent,
        burn_tx: TxHash,
        progress: BridgeProgress,
    ) -> Result<()> {
        match self {
            Self::Human(reporter) => reporter.report_progress(intent, burn_tx, progress),
            Self::Json(reporter) => reporter.report_progress(intent, burn_tx, progress),
        }
    }

    fn report_intent(&self, intent: &BridgeIntent) -> Result<()> {
        match self {
            Self::Human(reporter) => Reporter::report_intent(reporter, intent),
            Self::Json(reporter) => reporter.report_intent(intent),
        }
    }

    fn report_dry_run_complete(&self) -> Result<()> {
        match self {
            Self::Human(reporter) => Reporter::report_dry_run_complete(reporter),
            Self::Json(reporter) => reporter.report_dry_run_complete(),
        }
    }

    fn report_workflow_start(&self) -> Result<()> {
        match self {
            Self::Human(reporter) => Reporter::report_workflow_start(reporter),
            Self::Json(reporter) => reporter.report_workflow_start(),
        }
    }

    fn report_outcome(&self, outcome: &BridgeOutcome) -> Result<()> {
        match self {
            Self::Human(reporter) => Reporter::report_outcome(reporter, outcome),
            Self::Json(reporter) => reporter.report_outcome(outcome),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HumanReporter;

fn wallet_label(wallet: WalletConfig) -> String {
    match wallet {
        WalletConfig::Trezor { account: index } => {
            let number = u64::from(index) + 1;
            format!("Trezor ETH address #{number} (index {index})")
        }
    }
}

pub(crate) trait Reporter {
    fn report_burn(&self, route: RouteConfig, burn_tx: TxHash) -> Result<()>;

    fn report_progress(
        &self,
        intent: &BridgeIntent,
        burn_tx: TxHash,
        progress: BridgeProgress,
    ) -> Result<()>;

    fn report_intent(&self, intent: &BridgeIntent) -> Result<()>;

    fn report_dry_run_complete(&self) -> Result<()>;

    fn report_workflow_start(&self) -> Result<()>;

    fn report_outcome(&self, outcome: &BridgeOutcome) -> Result<()>;
}

impl Reporter for HumanReporter {
    fn report_burn(&self, route: RouteConfig, burn_tx: TxHash) -> Result<()> {
        let mut out = io::stdout().lock();
        writeln!(out, "Burn submitted: {burn_tx}")?;
        writeln!(out, "Check with {}", status_command(route, burn_tx))?;
        out.flush()?;
        Ok(())
    }

    fn report_progress(
        &self,
        intent: &BridgeIntent,
        burn_tx: TxHash,
        progress: BridgeProgress,
    ) -> Result<()> {
        let mut out = io::stdout().lock();
        write_progress(&mut out, intent, burn_tx, progress)?;
        out.flush()?;
        Ok(())
    }

    fn report_intent(&self, intent: &BridgeIntent) -> Result<()> {
        HumanReporter::report_intent(self, intent);
        Ok(())
    }

    fn report_dry_run_complete(&self) -> Result<()> {
        HumanReporter::report_dry_run_complete(self);
        Ok(())
    }

    fn report_workflow_start(&self) -> Result<()> {
        HumanReporter::report_workflow_start(self);
        Ok(())
    }

    fn report_outcome(&self, outcome: &BridgeOutcome) -> Result<()> {
        HumanReporter::report_outcome(self, outcome);
        Ok(())
    }
}

pub(super) fn status_command(route: RouteConfig, burn_tx: TxHash) -> String {
    format!(
        "cctp status --from {} --to {} --burn-tx {burn_tx}",
        route.from(),
        route.to()
    )
}

#[derive(Clone, Copy, Debug, Serialize)]
struct ReceiptSchedule {
    #[serde(flatten)]
    polling: PollingConfig,
    scheduled_sleep_secs: u64,
}

fn duration_label(seconds: u64) -> String {
    if seconds.is_multiple_of(3600) {
        format!("{} h", seconds / 3600)
    } else if seconds.is_multiple_of(60) {
        format!("{} min", seconds / 60)
    } else {
        format!("{seconds} s")
    }
}

impl std::fmt::Display for ReceiptSchedule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let attempts = self.polling.max_attempts();
        let interval = duration_label(self.polling.poll_interval_secs());
        let total = duration_label(self.scheduled_sleep_secs);
        if attempts == 1 {
            return write!(
                f,
                "one check followed by a {interval} wait if unreceived, plus RPC time"
            );
        }
        write!(
            f,
            "{attempts} checks, {interval} interval, up to {total} of scheduled waits plus RPC time"
        )
    }
}

pub(super) fn write_progress(
    out: &mut impl Write,
    intent: &BridgeIntent,
    burn_tx: TxHash,
    progress: BridgeProgress,
) -> io::Result<()> {
    match progress {
        BridgeProgress::AwaitingAttestation => {
            writeln!(out, "Burn confirmed. Waiting for Circle attestation.")
        }
        BridgeProgress::WaitingForRelayer => {
            let schedule = intent.receive_polling;
            let from = intent.route.from();
            let to = intent.route.to();
            let WalletConfig::Trezor { account } = intent.relay.account().wallet;
            writeln!(out, "Attestation ready. Waiting for a relayer on {to}.")?;
            writeln!(out, "Checking now. The schedule allows {schedule}.")?;
            if schedule.polling.max_attempts() > 1 {
                let interval = duration_label(schedule.polling.poll_interval_secs());
                writeln!(
                    out,
                    "If still pending, the next check starts {interval} after this check returns."
                )?;
            }
            writeln!(out, "Do not repeat the burn. Run this in another terminal.")?;
            writeln!(out, "{}", status_command(intent.route, burn_tx))?;
            writeln!(
                out,
                "Ready to mint (ready_to_mint) means the simulation passed. A mint may still be pending.\nTo recover this burn yourself and pay destination gas, follow these steps.\nStop the waiting process first. Never run concurrent signers or retry a pending mint."
            )?;
            writeln!(
                out,
                "cctp recover --from {from} --to {to} --burn-tx {burn_tx} --relay-trezor-account {account}"
            )
        }
        BridgeProgress::RelayWaitExpired => writeln!(
            out,
            "Relay wait expired. Checking whether fallback self-relay is needed."
        ),
        BridgeProgress::RelayCheckFailed => writeln!(
            out,
            "Destination receipt check failed. Stopping without self-relay. Check status before recovery."
        ),
        BridgeProgress::PreparingMint => writeln!(out, "{MINT_PROMPT}"),
        BridgeProgress::MintSubmitted { mint_tx } => write_pending_mint(out, mint_tx),
    }
}

fn write_pending_mint(out: &mut impl Write, hash: TxHash) -> io::Result<()> {
    writeln!(out, "Submitted destination mint {hash}")?;
    writeln!(out, "Waiting for a receipt. Do not retry while pending.")
}

const MINT_PROMPT: &str = "Checking for an existing mint. If needed, review the destination mint signature request on your Trezor.";

impl HumanReporter {
    fn report_intent(&self, intent: &BridgeIntent) {
        println!("Bridge intent");
        println!("Route: {} ({})", intent.route, intent.provenance.route);
        self.report_provider_check(
            &intent.provider_validation.source,
            &intent.provenance.rpc.source,
        );
        self.report_provider_check(
            &intent.provider_validation.destination,
            &intent.provenance.rpc.destination,
        );
        self.report_wallet_account("Source", &intent.source_account);
        println!(
            "Source wallet source: wallet {}, account {}",
            intent.provenance.source_wallet.wallet, intent.provenance.source_wallet.account
        );
        println!(
            "Recipient: {} ({})",
            intent.recipient, intent.provenance.recipient
        );
        println!("USDC: {}", intent.usdc);
        println!(
            "Amount: {} USDC ({})",
            intent.amount, intent.provenance.amount
        );
        self.report_transfer_mode(&intent.transfer, intent.provenance.fast_mode);
        println!("Fee cap source: {}", intent.provenance.max_fee);
        println!(
            "Relay: {} ({})",
            relay_policy_label(intent.relay),
            intent.provenance.relay_mode
        );
        match intent.relay {
            ResolvedRelay::SelfRelay { account } => {
                self.report_wallet_account("Relay", &account);
                println!("Relay wallet source: {}", intent.provenance.relay_wallet);
            }
            ResolvedRelay::WaitForRelayer { fallback } => {
                println!("After attestation, allow {}.", intent.receive_polling);
                println!(
                    "If the wait expires, the fallback signer pays destination gas for any mint it submits."
                );
                self.report_wallet_account("Relay fallback", &fallback.account());
                println!("Relay wallet source: {}", intent.provenance.relay_wallet);
            }
        }
        println!(
            "TokenMessengerV2 approval spender: {}",
            intent.contracts.token_messenger
        );
        println!(
            "MessageTransmitterV2 destination contract: {}",
            intent.contracts.message_transmitter
        );
        println!(
            "Destination domain: {}",
            intent.contracts.destination_domain
        );
    }

    fn report_provider_check(&self, check: &ProviderChainCheck, endpoint: &RpcEndpointProvenance) {
        println!(
            "{} verified: {} (chain id {}, endpoint {}, {})",
            check.role.report_label(),
            check.expected.display_label(),
            check.actual_chain_id,
            endpoint.redacted_endpoint,
            endpoint.source
        );
    }

    fn report_wallet_account(&self, label: &str, account: &WalletAccount) {
        println!("{label} role: {}", account.role);
        println!("{label} wallet: {}", wallet_label(account.wallet));
        println!("{label} derivation: {}", account.derivation_path());
        println!(
            "{label} chain: {} (chain id {})",
            account.chain_label(),
            account.chain_id()
        );
        println!("{label} address: {}", account.address);
    }

    fn report_transfer_mode(
        &self,
        transfer: &ResolvedTransferMode,
        fast_source: ConfigValueSource,
    ) {
        let mode = transfer.transfer_mode();
        println!("Mode: {} (fast mode {})", mode_label(&mode), fast_source);
        if let ResolvedTransferMode::Fast(fee) = *transfer {
            println!(
                "Fast live fee: {} bps ({} USDC for this amount)",
                fee.live_fee.minimum_fee,
                UsdcAmount::from_atomic(fee.live_fee_amount)
            );
            match fee.cap_source {
                FastFeeCapSource::LiveBuffered { buffer_percent } => {
                    println!(
                        "Fast fee cap: {} USDC (live fee + {buffer_percent}% buffer)",
                        UsdcAmount::from_atomic(fee.max_fee)
                    );
                }
                FastFeeCapSource::Manual => {
                    println!(
                        "Fast fee cap: {} USDC (manual cap)",
                        UsdcAmount::from_atomic(fee.max_fee)
                    );
                }
            }
        }
    }

    fn report_dry_run_complete(&self) {
        println!("Dry run complete. No transactions sent.");
    }

    fn report_workflow_start(&self) {
        println!("Starting bridge workflow.");
    }

    fn report_outcome(&self, outcome: &BridgeOutcome) {
        println!("Source sender: {}", outcome.source_sender);
        println!("Recipient: {}", outcome.recipient);
        println!("TokenMessengerV2: {}", outcome.token_messenger);
        println!("Destination domain: {}", outcome.destination_domain);
        match outcome.approval {
            ApprovalOutcome::Skipped { allowance } => {
                println!("Existing USDC allowance is sufficient: {allowance} atomic units.");
            }
            ApprovalOutcome::Sent { tx_hash } => {
                println!("Approval tx: {tx_hash}");
            }
        }
        println!("Burn tx: {}", outcome.burn_tx);
        println!(
            "Attestation ready. Canonical message bytes: {}",
            outcome.attestation.message_len
        );
        match outcome.completion {
            CompletionOutcome::RelayerCompleted => {
                println!("Transfer completed by a permissionless relayer.");
            }
            CompletionOutcome::SelfRelayMinted { tx_hash } => {
                println!("Destination mint confirmed: {tx_hash}");
            }
            CompletionOutcome::SelfRelayAlreadyCompleted => {
                println!("Transfer was already completed by a relayer.");
            }
            CompletionOutcome::FallbackSelfRelayMinted { tx_hash } => {
                println!("Fallback mint confirmed: {tx_hash}");
            }
            CompletionOutcome::FallbackSelfRelayAlreadyCompleted => {
                println!("Transfer was already completed before fallback mint.");
            }
        }
        println!("Transfer complete.");
    }
}

#[derive(Clone, Debug)]
pub(crate) struct JsonReporter<S = StdoutJsonReportSink> {
    sink: S,
}

impl JsonReporter<StdoutJsonReportSink> {
    const fn stdout() -> Self {
        Self {
            sink: StdoutJsonReportSink,
        }
    }
}

#[cfg(test)]
impl<S> JsonReporter<S> {
    pub(crate) const fn new(sink: S) -> Self {
        Self { sink }
    }
}

impl<S> Reporter for JsonReporter<S>
where
    S: JsonReportSink,
{
    fn report_burn(&self, route: RouteConfig, burn_tx: TxHash) -> Result<()> {
        self.report_event(JsonReportEvent::BurnSubmitted {
            route: JsonRoute(route),
            burn_tx,
        })
    }

    fn report_progress(
        &self,
        _intent: &BridgeIntent,
        burn_tx: TxHash,
        progress: BridgeProgress,
    ) -> Result<()> {
        self.report_event(JsonReportEvent::BridgeProgress { burn_tx, progress })
    }

    fn report_intent(&self, intent: &BridgeIntent) -> Result<()> {
        self.report_event(JsonReportEvent::BridgeIntent(Box::new(json_bridge_intent(
            intent,
        ))))
    }

    fn report_dry_run_complete(&self) -> Result<()> {
        self.report_event(JsonReportEvent::DryRunComplete(JsonDryRunComplete {
            run_mode: BridgeRunMode::DryRun,
        }))
    }

    fn report_workflow_start(&self) -> Result<()> {
        self.report_event(JsonReportEvent::WorkflowStart(JsonWorkflowStart {
            status: JsonWorkflowStatus::Started,
        }))
    }

    fn report_outcome(&self, outcome: &BridgeOutcome) -> Result<()> {
        self.report_event(JsonReportEvent::BridgeOutcome(Box::new(
            json_bridge_outcome(outcome),
        )))
    }
}

impl<S> JsonReporter<S>
where
    S: JsonReportSink,
{
    fn report_event(&self, event: JsonReportEvent) -> Result<()> {
        self.sink.write_json(&event)
    }
}

pub(crate) trait JsonReportSink {
    fn write_json<T>(&self, event: &T) -> Result<()>
    where
        T: Serialize;
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StdoutJsonReportSink;

impl JsonReportSink for StdoutJsonReportSink {
    fn write_json<T>(&self, event: &T) -> Result<()>
    where
        T: Serialize,
    {
        let mut stdout = io::stdout().lock();
        serde_json::to_writer(&mut stdout, event).wrap_err("failed to write JSON report")?;
        writeln!(stdout).wrap_err("failed to finish JSON report line")?;
        stdout.flush().wrap_err("failed to flush JSON report")
    }
}

#[derive(Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
enum JsonReportEvent {
    BridgeIntent(Box<JsonBridgeIntent>),
    DryRunComplete(JsonDryRunComplete),
    WorkflowStart(JsonWorkflowStart),
    BurnSubmitted {
        route: JsonRoute,
        burn_tx: TxHash,
    },
    BridgeProgress {
        burn_tx: TxHash,
        #[serde(flatten)]
        progress: BridgeProgress,
    },
    BridgeOutcome(Box<JsonBridgeOutcome>),
}

impl ConfiguredReporter {
    pub(crate) fn report_recovery(
        &self,
        config: &crate::config::BurnConfig,
        progress: Progress<'_>,
    ) -> Result<()> {
        let route = config.route;
        let burn_tx = config.burn_tx;
        let contract = route
            .cctp_route()
            .destination_chain()
            .message_transmitter_v2_address()?;
        match self {
            Self::Human(_) => {
                let mut out = io::stdout().lock();
                writeln!(
                    out,
                    "{route} (chain {} -> {}), burn {burn_tx}",
                    route.source_chain_id(),
                    route.destination_chain_id()
                )?;
                match progress {
                    Progress::AwaitingReceipt => writeln!(
                        out,
                        "No source receipt yet. Check the hash and retry status; do not repeat the burn."
                    )?,
                    Progress::AwaitingAttestation => {
                        writeln!(out, "Burn confirmed. Waiting for Circle attestation.")?
                    }
                    Progress::AlreadyReceived => {
                        writeln!(out, "Already received on the destination. No mint needed.")?
                    }
                    Progress::Ready(burn) | Progress::Intent(burn, _) => {
                        writeln!(
                            out,
                            "Ready to mint: {} USDC burned, {} USDC fee (cap {} USDC)",
                            burn.amount, burn.fee, burn.max_fee
                        )?;
                        writeln!(out, "Recipient: {}", burn.recipient)?;
                        writeln!(out, "Executed finality: {}", burn.finality)?;
                        writeln!(out, "Destination MessageTransmitterV2: {contract}")?;
                        writeln!(
                            out,
                            "Mint simulation passed. A pending transaction may still exist. Do not sign twice or repeat the burn."
                        )?;
                        if let Progress::Intent(_, account) = progress {
                            writeln!(
                                out,
                                "Self-relay only. Gas payer: {} at {}",
                                wallet_label(account.wallet),
                                account.address
                            )?;
                            writeln!(out, "Gas payer derivation: {}", account.derivation_path())?;
                        }
                    }
                    Progress::PreparingMint => writeln!(out, "{MINT_PROMPT}")?,
                    Progress::Submitted(hash) => write_pending_mint(&mut out, hash)?,
                    Progress::Confirmed(hash) => {
                        writeln!(out, "Destination mint confirmed: {hash}")?
                    }
                }
                out.flush()?;
                Ok(())
            }
            Self::Json(reporter) => reporter
                .sink
                .write_json(&recovery_event(route, burn_tx, contract, progress)),
        }
    }
}

fn recovery_event(
    route: RouteConfig,
    burn_tx: TxHash,
    contract: Address,
    progress: Progress<'_>,
) -> serde_json::Value {
    use serde_json::json;
    let mut data = json!({"route": JsonRoute(route), "burn_tx": burn_tx});
    let event = match progress {
        Progress::AwaitingReceipt => "awaiting_receipt",
        Progress::AwaitingAttestation => "awaiting_attestation",
        Progress::AlreadyReceived => "already_received",
        Progress::Ready(burn) | Progress::Intent(burn, _) => {
            data["amount"] = json!(json_usdc_amount(burn.amount));
            data["fee"] = json!(json_usdc_amount(burn.fee));
            data["max_fee"] = json!(json_usdc_amount(burn.max_fee));
            data["recipient"] = json!(burn.recipient);
            data["finality"] = json!(burn.finality);
            data["message_transmitter"] = json!(contract);
            if let Progress::Intent(_, account) = progress {
                data["gas_payer"] = json!(JsonWalletAccount(account));
                "recovery_intent"
            } else {
                "ready_to_mint"
            }
        }
        Progress::PreparingMint => "preparing_mint",
        Progress::Submitted(hash) => {
            data["mint_tx"] = json!(hash);
            "mint_submitted"
        }
        Progress::Confirmed(hash) => {
            data["mint_tx"] = json!(hash);
            "mint_confirmed"
        }
    };
    json!({"event":event,"data":data})
}

#[derive(Serialize)]
struct JsonBridgeIntent {
    route: JsonRoute,
    signer: JsonWalletAccount,
    relay_signer: JsonWalletAccount,
    recipient: Address,
    usdc: Address,
    amount: JsonAmount,
    mode: JsonTransferMode,
    relay_policy: JsonRelayPolicy,
    provider_checks: JsonProviderChecks,
    contracts: JsonContracts,
    provenance: JsonIntentProvenance,
}

struct JsonRoute(RouteConfig);

impl Serialize for JsonRoute {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let route = self.0;
        let mut state = serializer.serialize_struct("JsonRoute", 3)?;
        state.serialize_field("label", &route.to_string())?;
        state.serialize_field(
            "source",
            &JsonRouteChain {
                chain: route.from(),
            },
        )?;
        state.serialize_field("destination", &JsonRouteChain { chain: route.to() })?;
        state.end()
    }
}

struct JsonRouteChain {
    chain: ChainArg,
}

impl Serialize for JsonRouteChain {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let named_chain = self.chain.named_chain();
        let mut state = serializer.serialize_struct("JsonRouteChain", 4)?;
        state.serialize_field("cli", &self.chain)?;
        state.serialize_field("chain", &named_chain)?;
        state.serialize_field("label", &self.chain.display_label())?;
        state.serialize_field("chain_id", &self.chain.chain_id())?;
        state.end()
    }
}

struct JsonWalletAccount(WalletAccount);

impl Serialize for JsonWalletAccount {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let account = self.0;
        let mut state = serializer.serialize_struct("JsonWalletAccount", 5)?;
        state.serialize_field("role", &JsonDisplay(account.role))?;
        state.serialize_field("wallet", &JsonDisplay(account.wallet))?;
        state.serialize_field("derivation_path", &JsonDisplay(account.derivation_path()))?;
        state.serialize_field(
            "chain",
            &JsonChainIdentity {
                chain: account.chain,
            },
        )?;
        state.serialize_field("address", &account.address)?;
        state.end()
    }
}

struct JsonChainIdentity {
    chain: ChainArg,
}

impl Serialize for JsonChainIdentity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("JsonChainIdentity", 3)?;
        state.serialize_field("chain", &self.chain.named_chain())?;
        state.serialize_field("label", &self.chain.display_label())?;
        state.serialize_field("chain_id", &self.chain.chain_id())?;
        state.end()
    }
}

#[derive(Serialize)]
struct JsonAmount {
    #[serde(serialize_with = "serialize_display")]
    usdc: UsdcAmount,
    #[serde(serialize_with = "serialize_display")]
    atomic: U256,
}

#[derive(Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum JsonTransferMode {
    Standard,
    Fast { fast_fee: JsonFastFee },
}

#[derive(Serialize)]
struct JsonFastFee {
    live_fee_bps: FeeBps,
    live_fee_amount: JsonAmount,
    max_fee: JsonAmount,
    cap_source: FastFeeCapSource,
}

#[derive(Serialize)]
struct JsonRelayPolicy {
    mode: RelayMode,
    policy: &'static str,
    #[serde(serialize_with = "serialize_display")]
    source: ConfigValueSource,
    destination_provider: JsonDestinationProvider,
    fallback: Option<JsonRelayFallbackPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receive_polling: Option<ReceiptSchedule>,
    #[serde(serialize_with = "serialize_display")]
    relay_wallet: RelayWalletProvenance,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum JsonDestinationProvider {
    SelfRelaySigner,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum JsonRelayFallbackPolicy {
    SelfRelaySigner,
}

#[derive(Serialize)]
struct JsonProviderChecks {
    source: JsonProviderCheck,
    destination: JsonProviderCheck,
}

#[derive(Serialize)]
struct JsonProviderCheck {
    role: &'static str,
    expected: JsonChainIdentity,
    actual_chain_id: u64,
    endpoint: JsonRpcEndpoint,
}

#[derive(Serialize)]
struct JsonRpcEndpoint {
    redacted: String,
    #[serde(serialize_with = "serialize_display")]
    source: ConfigValueSource,
}

#[derive(Serialize)]
struct JsonContracts {
    token_messenger: Address,
    message_transmitter: Address,
    destination_domain: JsonCctpDomain,
}

struct JsonCctpDomain(DomainId);

impl Serialize for JsonCctpDomain {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("JsonCctpDomain", 2)?;
        state.serialize_field("domain", &self.0)?;
        state.serialize_field("domain_id", &self.0.as_u32())?;
        state.end()
    }
}

#[derive(Serialize)]
struct JsonIntentProvenance {
    #[serde(serialize_with = "serialize_display")]
    route: RouteConfigProvenance,
    #[serde(serialize_with = "serialize_display")]
    amount: ConfigValueSource,
    #[serde(serialize_with = "serialize_display")]
    recipient: RecipientProvenance,
    source_wallet: JsonSourceWalletProvenance,
    #[serde(serialize_with = "serialize_display")]
    relay_wallet: RelayWalletProvenance,
    #[serde(serialize_with = "serialize_display")]
    relay_mode: ConfigValueSource,
    #[serde(serialize_with = "serialize_display")]
    fast_mode: ConfigValueSource,
    #[serde(serialize_with = "serialize_display")]
    max_fee: MaxFeeProvenance,
    #[serde(serialize_with = "serialize_display")]
    output: ConfigValueSource,
}

#[derive(Serialize)]
struct JsonSourceWalletProvenance {
    #[serde(serialize_with = "serialize_display")]
    wallet: ConfigValueSource,
    #[serde(serialize_with = "serialize_display")]
    account: ConfigValueSource,
}

#[derive(Serialize)]
struct JsonDryRunComplete {
    run_mode: BridgeRunMode,
}

#[derive(Serialize)]
struct JsonWorkflowStart {
    status: JsonWorkflowStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum JsonWorkflowStatus {
    Started,
}

#[derive(Serialize)]
struct JsonBridgeOutcome {
    status: JsonBridgeStatus,
    source_sender: Address,
    recipient: Address,
    token_messenger: Address,
    destination_domain: JsonCctpDomain,
    approval: JsonApprovalOutcome,
    burn: JsonTransactionStatus,
    attestation: JsonAttestationOutcome,
    completion: JsonCompletionOutcome,
    transactions: JsonTransactions,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum JsonBridgeStatus {
    Complete,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum JsonApprovalOutcome {
    SkippedExistingAllowance {
        #[serde(serialize_with = "serialize_display")]
        allowance_atomic: U256,
    },
    Confirmed {
        tx_hash: TxHash,
    },
}

#[derive(Serialize)]
struct JsonTransactionStatus {
    status: JsonTransactionStatusKind,
    tx_hash: TxHash,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum JsonTransactionStatusKind {
    Confirmed,
}

#[derive(Serialize)]
struct JsonAttestationOutcome {
    status: JsonAttestationStatus,
    canonical_message_bytes: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum JsonAttestationStatus {
    Ready,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum JsonCompletionOutcome {
    RelayerCompleted,
    SelfRelayMinted { tx_hash: TxHash },
    SelfRelayAlreadyCompleted,
    FallbackSelfRelayMinted { tx_hash: TxHash },
    FallbackSelfRelayAlreadyCompleted,
}

#[derive(Serialize)]
struct JsonTransactions {
    approval: Option<TxHash>,
    burn: TxHash,
    mint: Option<TxHash>,
}

fn serialize_display<T, S>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
where
    T: std::fmt::Display,
    S: Serializer,
{
    serializer.serialize_str(&value.to_string())
}

struct JsonDisplay<T>(T);

impl<T> Serialize for JsonDisplay<T>
where
    T: std::fmt::Display,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}

const fn relay_policy_label(relay: ResolvedRelay) -> &'static str {
    match relay {
        ResolvedRelay::WaitForRelayer { .. } => {
            "wait for any permissionless relayer, then self-relay fallback"
        }
        ResolvedRelay::SelfRelay { .. } => "self-relay on destination chain",
    }
}

fn json_bridge_intent(intent: &BridgeIntent) -> JsonBridgeIntent {
    let relay_account = intent.relay.account();
    let (fallback, receive_polling) = match intent.relay {
        ResolvedRelay::WaitForRelayer { .. } => (
            Some(JsonRelayFallbackPolicy::SelfRelaySigner),
            Some(intent.receive_polling),
        ),
        ResolvedRelay::SelfRelay { .. } => (None, None),
    };
    JsonBridgeIntent {
        route: JsonRoute(intent.route),
        signer: json_wallet_account(&intent.source_account),
        relay_signer: json_wallet_account(&relay_account),
        recipient: intent.recipient,
        usdc: intent.usdc,
        amount: json_usdc_amount(intent.amount),
        mode: json_transfer_mode(&intent.transfer),
        relay_policy: JsonRelayPolicy {
            mode: intent.relay.mode(),
            policy: relay_policy_label(intent.relay),
            source: intent.provenance.relay_mode,
            destination_provider: JsonDestinationProvider::SelfRelaySigner,
            fallback,
            receive_polling,
            relay_wallet: intent.provenance.relay_wallet,
        },
        provider_checks: JsonProviderChecks {
            source: json_provider_check(
                &intent.provider_validation.source,
                &intent.provenance.rpc.source,
            ),
            destination: json_provider_check(
                &intent.provider_validation.destination,
                &intent.provenance.rpc.destination,
            ),
        },
        contracts: JsonContracts {
            token_messenger: intent.contracts.token_messenger,
            message_transmitter: intent.contracts.message_transmitter,
            destination_domain: json_cctp_domain(intent.contracts.destination_domain),
        },
        provenance: JsonIntentProvenance {
            route: intent.provenance.route,
            amount: intent.provenance.amount,
            recipient: intent.provenance.recipient,
            source_wallet: JsonSourceWalletProvenance {
                wallet: intent.provenance.source_wallet.wallet,
                account: intent.provenance.source_wallet.account,
            },
            relay_wallet: intent.provenance.relay_wallet,
            relay_mode: intent.provenance.relay_mode,
            fast_mode: intent.provenance.fast_mode,
            max_fee: intent.provenance.max_fee,
            output: intent.provenance.output,
        },
    }
}

fn json_wallet_account(account: &WalletAccount) -> JsonWalletAccount {
    JsonWalletAccount(*account)
}

fn json_provider_check(
    check: &ProviderChainCheck,
    endpoint: &RpcEndpointProvenance,
) -> JsonProviderCheck {
    JsonProviderCheck {
        role: check.role.report_label(),
        expected: JsonChainIdentity {
            chain: check.expected.chain,
        },
        actual_chain_id: check.actual_chain_id,
        endpoint: JsonRpcEndpoint {
            redacted: endpoint.redacted_endpoint.clone(),
            source: endpoint.source,
        },
    }
}

fn json_transfer_mode(transfer: &ResolvedTransferMode) -> JsonTransferMode {
    match *transfer {
        ResolvedTransferMode::Standard => JsonTransferMode::Standard,
        ResolvedTransferMode::Fast(fee) => JsonTransferMode::Fast {
            fast_fee: JsonFastFee {
                live_fee_bps: fee.live_fee.minimum_fee,
                live_fee_amount: json_atomic_usdc_amount(fee.live_fee_amount),
                max_fee: json_atomic_usdc_amount(fee.max_fee),
                cap_source: fee.cap_source,
            },
        },
    }
}

fn json_cctp_domain(domain: DomainId) -> JsonCctpDomain {
    JsonCctpDomain(domain)
}

fn json_usdc_amount(amount: UsdcAmount) -> JsonAmount {
    JsonAmount {
        usdc: amount,
        atomic: amount.atomic(),
    }
}

fn json_atomic_usdc_amount(atomic: U256) -> JsonAmount {
    json_usdc_amount(UsdcAmount::from_atomic(atomic))
}

fn json_bridge_outcome(outcome: &BridgeOutcome) -> JsonBridgeOutcome {
    let approval_tx = match outcome.approval {
        ApprovalOutcome::Skipped { .. } => None,
        ApprovalOutcome::Sent { tx_hash } => Some(tx_hash),
    };
    let mint_tx = match outcome.completion {
        CompletionOutcome::RelayerCompleted
        | CompletionOutcome::SelfRelayAlreadyCompleted
        | CompletionOutcome::FallbackSelfRelayAlreadyCompleted => None,
        CompletionOutcome::SelfRelayMinted { tx_hash }
        | CompletionOutcome::FallbackSelfRelayMinted { tx_hash } => Some(tx_hash),
    };

    JsonBridgeOutcome {
        status: JsonBridgeStatus::Complete,
        source_sender: outcome.source_sender,
        recipient: outcome.recipient,
        token_messenger: outcome.token_messenger,
        destination_domain: json_cctp_domain(outcome.destination_domain),
        approval: match outcome.approval {
            ApprovalOutcome::Skipped { allowance } => {
                JsonApprovalOutcome::SkippedExistingAllowance {
                    allowance_atomic: allowance,
                }
            }
            ApprovalOutcome::Sent { tx_hash } => JsonApprovalOutcome::Confirmed { tx_hash },
        },
        burn: JsonTransactionStatus {
            status: JsonTransactionStatusKind::Confirmed,
            tx_hash: outcome.burn_tx,
        },
        attestation: JsonAttestationOutcome {
            status: JsonAttestationStatus::Ready,
            canonical_message_bytes: outcome.attestation.message_len,
        },
        completion: match outcome.completion {
            CompletionOutcome::RelayerCompleted => JsonCompletionOutcome::RelayerCompleted,
            CompletionOutcome::SelfRelayMinted { tx_hash } => {
                JsonCompletionOutcome::SelfRelayMinted { tx_hash }
            }
            CompletionOutcome::SelfRelayAlreadyCompleted => {
                JsonCompletionOutcome::SelfRelayAlreadyCompleted
            }
            CompletionOutcome::FallbackSelfRelayMinted { tx_hash } => {
                JsonCompletionOutcome::FallbackSelfRelayMinted { tx_hash }
            }
            CompletionOutcome::FallbackSelfRelayAlreadyCompleted => {
                JsonCompletionOutcome::FallbackSelfRelayAlreadyCompleted
            }
        },
        transactions: JsonTransactions {
            approval: approval_tx,
            burn: outcome.burn_tx,
            mint: mint_tx,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trezor_labels_pair_device_numbers_with_cli_indices() {
        assert_eq!(
            wallet_label(WalletConfig::Trezor { account: 0 }),
            "Trezor ETH address #1 (index 0)"
        );
        assert_eq!(
            wallet_label(WalletConfig::Trezor { account: 1 }),
            "Trezor ETH address #2 (index 1)"
        );
    }
}
