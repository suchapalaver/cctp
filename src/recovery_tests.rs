use super::*;
use crate::{
    Cli, Commands, ConfirmationError, chain::ChainArg, recovery_message::BurnError,
    wallet::WalletRole,
};
use alloy::{primitives::Bytes, sol_types::SolEvent};
use cctp_rs::{AttestationStatus, MessageTransmitterV2::MessageSent, V2Message};
use clap::Parser;
use serde_json::json;
use std::cell::RefCell;

fn config() -> Result<BurnConfig> {
    let cli = Cli::try_parse_from([
        "cctp",
        "status",
        "--from",
        "hyperevm",
        "--to",
        "ethereum",
        "--burn-tx",
        &TxHash::repeat_byte(1).to_string(),
        "--hyperevm-rpc",
        "https://source.example",
        "--ethereum-rpc",
        "https://destination.example",
    ])?;
    let Commands::Status(args) = cli.command else {
        eyre::bail!("expected status");
    };
    CliConfigService::default().burn_config(args)
}

// Synthetic CCTP v2 header and USDC body, before Circle fills in the nonce and finality.
fn message() -> Vec<u8> {
    let mut bytes = vec![0; 376];
    bytes[0..4].copy_from_slice(&1u32.to_be_bytes());
    bytes[4..8].copy_from_slice(&19u32.to_be_bytes());
    let messenger = cctp_rs::CCTP_V2_TOKEN_MESSENGER_MAINNET.into_word();
    bytes[44..76].copy_from_slice(messenger.as_slice());
    bytes[76..108].copy_from_slice(messenger.as_slice());
    bytes[140..144].copy_from_slice(&2000u32.to_be_bytes());
    bytes[148..152].copy_from_slice(&1u32.to_be_bytes());
    bytes[152..184].copy_from_slice(cctp_rs::HYPEREVM_USDC_ADDRESS.into_word().as_slice());
    bytes[184..216].copy_from_slice(Address::repeat_byte(2).into_word().as_slice());
    bytes[244..248].copy_from_slice(&1_000_000u32.to_be_bytes());
    bytes[248..280].copy_from_slice(Address::repeat_byte(3).into_word().as_slice());
    bytes
}

fn receipt(bytes: Vec<u8>, logs: usize, status: &str) -> Result<TransactionReceipt> {
    let log = json!({
        "address": cctp_rs::CCTP_V2_MESSAGE_TRANSMITTER_MAINNET,
        "transactionHash": TxHash::repeat_byte(1), "transactionIndex": "0x0", "blockNumber": "0x1",
        "blockHash": TxHash::repeat_byte(8), "logIndex": "0x0", "removed": false,
        "topics": [MessageSent::SIGNATURE_HASH],
        "data": Bytes::from(MessageSent { message: bytes.into() }.encode_data())
    });
    Ok(serde_json::from_value(json!({
        "transactionHash": TxHash::repeat_byte(1), "transactionIndex": "0x0", "blockNumber": "0x1",
        "from": Address::repeat_byte(3), "to": cctp_rs::CCTP_V2_TOKEN_MESSENGER_MAINNET,
        "blockHash": TxHash::repeat_byte(8), "effectiveGasPrice": "0x1",
        "status": status, "type": "0x2", "logs": vec![log; logs],
        "cumulativeGasUsed":"0x1", "gasUsed":"0x1", "logsBloom":format!("0x{}", "0".repeat(512))
    }))?)
}

fn signed_message() -> Vec<u8> {
    let mut bytes = message();
    bytes[43] = 1;
    bytes[144..148].copy_from_slice(&2000u32.to_be_bytes());
    bytes
}

fn complete(bytes: Vec<u8>) -> V2Message {
    V2Message {
        status: AttestationStatus::Complete,
        message: Some(bytes.into()),
        attestation: Some(vec![1; 130].into()),
    }
}

#[test]
fn only_a_single_successful_matching_direct_burn_is_recoverable() -> Result<()> {
    let cfg = config()?;
    let parse = |r: &TransactionReceipt| SourceBurn::from_receipt(cfg.route, cfg.burn_tx, r);
    assert!(matches!(
        parse(&receipt(message(), 1, "0x0")?),
        Err(BurnError::Reverted)
    ));
    for count in [0, 2] {
        assert!(matches!(
            parse(&receipt(message(), count, "0x1")?),
            Err(BurnError::AmbiguousEvent)
        ));
    }
    let mut wrong = receipt(message(), 1, "0x1")?;
    wrong.block_hash = Some(TxHash::ZERO);
    assert!(matches!(parse(&wrong), Err(BurnError::WrongTransaction)));
    let mut wrong = receipt(message(), 1, "0x1")?;
    wrong.to = Some(Address::ZERO);
    assert!(matches!(parse(&wrong), Err(BurnError::WrongTransaction)));
    for index in [7, 11, 75, 139, 183, 279] {
        let mut bytes = message();
        bytes[index] ^= 1;
        assert!(parse(&receipt(bytes, 1, "0x1")?).is_err(), "offset {index}");
    }
    Ok(())
}

#[test]
fn recovery_cli_requires_a_payer_and_cannot_override_the_burn_or_skip_confirmation() {
    let hash = TxHash::repeat_byte(1).to_string();
    let args = [
        "cctp",
        "recover",
        "--from",
        "hyperevm",
        "--to",
        "ethereum",
        "--burn-tx",
        &hash,
    ];
    assert!(Cli::try_parse_from(args).is_err());
    let with_payer = args.into_iter().chain(["--relay-trezor-account", "0"]);
    assert!(Cli::try_parse_from(with_payer.clone()).is_ok());
    assert!(Cli::try_parse_from(with_payer.clone().chain(["--yes"])).is_err());
    assert!(Cli::try_parse_from(with_payer.clone().chain(["--amount", "1"])).is_err());
    assert!(
        Cli::try_parse_from(with_payer.chain(["--recipient", &Address::ZERO.to_string()])).is_err()
    );
}

#[test]
fn rejects_ambiguous_or_altered_attestations() -> Result<()> {
    let cfg = config()?;
    let source = receipt(message(), 1, "0x1")?;
    let check = |messages| {
        SourceBurn::from_receipt(cfg.route, cfg.burn_tx, &source)?
            .match_attestation(V2AttestationResponse { messages })
    };
    assert!(matches!(
        check(vec![complete(signed_message()), complete(signed_message())]),
        Err(BurnError::AmbiguousAttestation)
    ));
    assert!(check(vec![complete(vec![1])]).is_err());
    let mut incomplete = complete(signed_message());
    incomplete.attestation = None;
    assert!(matches!(
        check(vec![incomplete]),
        Err(BurnError::InvalidAttestation)
    ));
    for index in [7, 11, 43, 147, 183, 215, 247, 279, 311, 343] {
        let mut bytes = signed_message();
        bytes[index] ^= 1;
        assert!(check(vec![complete(bytes)]).is_err(), "offset {index}");
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    NoReceipt,
    Pending,
    Received,
    Offline,
    Invalid,
    Rejected,
    Cancelled,
    Race,
    Ready,
}

struct Mock {
    scenario: Scenario,
    calls: RefCell<Vec<&'static str>>,
}

impl Mock {
    fn record(&self, call: &'static str) {
        self.calls.borrow_mut().push(call);
    }

    async fn run(&self, action: Action) -> Result<()> {
        execute(&config()?, action, self, self, |event| {
            self.record(match event {
                Progress::AwaitingReceipt => "awaiting receipt",
                Progress::AwaitingAttestation => "pending",
                Progress::AlreadyReceived => "received",
                Progress::Ready(_) => "ready",
                Progress::Intent(burn, payer) => {
                    assert_eq!(burn.recipient, Address::repeat_byte(2));
                    assert_eq!(payer.address, Address::repeat_byte(4));
                    "intent"
                }
                Progress::PreparingMint => "preparing mint",
                Progress::Submitted(_) => "submitted",
                Progress::Confirmed(_) => "confirmed",
            });
            Ok(())
        })
        .await
    }
}

impl IntentApprovalService for Mock {
    fn confirm(&self, intent: Confirmation) -> Result<(), ConfirmationError> {
        let Confirmation::DestinationMint(amount) = intent else {
            return Err(ConfirmationError::NotConfirmed);
        };
        assert_eq!(amount.atomic(), alloy::primitives::U256::from(1_000_000));
        self.record("confirm");
        if self.scenario == Scenario::Cancelled {
            return Err(ConfirmationError::NotConfirmed);
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl RecoveryRuntime for Mock {
    type Signer = ();
    async fn validate(&self) -> Result<()> {
        Ok(())
    }
    async fn receipt(&self) -> Result<Option<TransactionReceipt>> {
        if self.scenario == Scenario::NoReceipt {
            return Ok(None);
        }
        Ok(Some(receipt(message(), 1, "0x1")?))
    }
    async fn attestation(&self) -> Result<Option<V2AttestationResponse>> {
        let entry = match self.scenario {
            Scenario::Pending => V2Message {
                status: AttestationStatus::PendingConfirmations,
                message: None,
                attestation: None,
            },
            Scenario::Invalid => complete(vec![1]),
            _ => complete(signed_message()),
        };
        Ok(Some(V2AttestationResponse {
            messages: vec![entry],
        }))
    }
    async fn received(&self, _: &AttestedBurn) -> Result<bool> {
        ensure!(self.scenario != Scenario::Offline, "destination offline");
        Ok(self.scenario == Scenario::Received)
    }
    async fn simulate(&self, _: &AttestedBurn) -> Result<()> {
        self.record("simulate");
        ensure!(self.scenario != Scenario::Rejected, "invalid signature");
        Ok(())
    }
    async fn destination_signer(&self, wallet: WalletConfig) -> Result<RelaySignerRuntime<()>> {
        self.record("destination signer");
        Ok(RelaySignerRuntime {
            signer: (),
            account: wallet.account_info(
                WalletRole::DestinationRelay,
                ChainArg::Ethereum,
                Address::repeat_byte(4),
            ),
        })
    }
    async fn mint_if_needed(
        &self,
        _: AttestedBurn,
        _: RelaySignerRuntime<()>,
    ) -> Result<MintResult> {
        self.record("mint if needed");
        if self.scenario == Scenario::Race {
            return Ok(MintResult::AlreadyRelayed);
        }
        Ok(MintResult::Minted(TxHash::repeat_byte(5)))
    }
    async fn confirm_mint(&self, _: TxHash) -> Result<()> {
        self.record("receipt");
        Ok(())
    }
}

fn recover() -> Action {
    Action::Recover(WalletConfig::Trezor { account: 1 })
}

#[tokio::test]
async fn status_and_non_actionable_burns_never_open_a_wallet() -> Result<()> {
    use Scenario::*;
    for (scenario, action, expected) in [
        (Ready, Action::Status, vec!["simulate", "ready"]),
        (NoReceipt, recover(), vec!["awaiting receipt"]),
        (Pending, recover(), vec!["pending"]),
        (Received, recover(), vec!["received"]),
    ] {
        let mock = Mock {
            scenario,
            calls: RefCell::default(),
        };
        mock.run(action).await?;
        assert_eq!(mock.calls.into_inner(), expected);
    }
    for scenario in [Offline, Invalid, Rejected] {
        let mock = Mock {
            scenario,
            calls: RefCell::default(),
        };
        assert!(mock.run(recover()).await.is_err());
        assert!(!mock.calls.borrow().contains(&"destination signer"));
    }
    Ok(())
}

#[tokio::test]
async fn recovery_requires_confirmation_and_handles_a_relayer_winning_the_race() -> Result<()> {
    for scenario in [Scenario::Cancelled, Scenario::Race, Scenario::Ready] {
        let mock = Mock {
            scenario,
            calls: RefCell::default(),
        };
        let result = mock.run(recover()).await;
        let mut expected = vec!["simulate", "destination signer", "intent", "confirm"];
        if scenario == Scenario::Cancelled {
            assert!(result.is_err());
        } else {
            result?;
            expected.extend(["preparing mint", "mint if needed"]);
            if scenario == Scenario::Race {
                expected.push("received");
            } else {
                expected.extend(["submitted", "receipt", "confirmed"]);
            }
        }
        assert_eq!(mock.calls.into_inner(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_burn_can_be_checked_recovered_and_checked_again() -> Result<()> {
    let mut mock = Mock {
        scenario: Scenario::Ready,
        calls: RefCell::default(),
    };
    mock.run(Action::Status).await?;
    mock.run(recover()).await?;
    mock.scenario = Scenario::Received;
    mock.run(Action::Status).await?;
    mock.run(recover()).await?;
    assert_eq!(
        mock.calls.into_inner(),
        [
            "simulate",
            "ready",
            "simulate",
            "destination signer",
            "intent",
            "confirm",
            "preparing mint",
            "mint if needed",
            "submitted",
            "receipt",
            "confirmed",
            "received",
            "received",
        ]
    );
    Ok(())
}
