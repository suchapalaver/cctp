# cctp

Small Trezor-backed CLI for bridging USDC with
[`cctp-rs`](https://crates.io/crates/cctp-rs).

The default supported production route is Ethereum mainnet to HyperEVM. The CLI
also has an explicit Ethereum Sepolia to Base Sepolia testnet route for dry-run
and test-funds validation before operational use. The CLI uses Alloy's Trezor
signer support and defaults to waiting for any permissionless relayer to complete
the destination mint, with a Trezor-backed self-relay fallback if the relayer
wait expires.

## Install

```sh
cargo install cctp --locked
cctp --version
```

Use `--locked` to install the dependency versions tested for the release.
Check the installed version before signing a transfer.

### Token overrides and EURC

Use the default USDC address for your source chain. Never supply EURC via
`--usdc` or the `usdc` configuration setting. A locked install of cctp 0.4.2
uses an SDK that can approve the wrong spender if given an EURC address.
Upgrade to 0.4.3 or later and check `cctp --version` before use.

Starting with 0.4.3, the CLI requires cctp-rs 9.1.1 or later. The SDK rejects
known source-chain EURC addresses before allowance checks, approvals or
burns. Other overrides still require independent verification. If you
previously supplied EURC, [review your source-chain allowances](https://github.com/suchapalaver/cctp-rs/issues/235)
and revoke unintended approvals using a trusted wallet. Upgrading cannot
revoke them.

## Development

Use the latest stable Rust release. Rustup and Nix both read
[`rust-toolchain.toml`](rust-toolchain.toml). Run `rustup update stable` for a
local rustup installation. CI compares the locked Nix compiler with stable
on every PR and daily. If they differ, run `nix flake update rust-overlay`,
rerun the checks below, and commit `flake.lock`.

The Nix shell supports x86-64 and ARM64 Linux and Apple Silicon macOS.
Use rustup on Intel macOS; the pinned Nixpkgs no longer supports it.
With [direnv](https://direnv.net/) and [nix-direnv](https://github.com/nix-community/nix-direnv),
entering the repo loads that shell automatically (`.envrc` uses `use flake`).
Allow it once with `direnv allow`.

In Cursor/VS Code, install the [direnv](https://marketplace.visualstudio.com/items?itemName=mkhl.direnv)
extension so rust-analyzer inherits the flake toolchain (`cc`, matching
`rustc`/`rust-analyzer`, and `RUST_SRC_PATH`), then reload the window.

Without direnv, enter the shell manually:

```sh
nix develop
```

Run the standard local checks through the shell:

```sh
nix develop -c cargo fmt -- --check
nix develop -c cargo clippy --all-targets --locked -- -D warnings
nix develop -c cargo test --locked
nix develop -c scripts/check-package-contents.sh --allow-dirty
```

Agent and Rust production rules for this CLI are documented in
[`AGENTS.md`](AGENTS.md) and [`docs/production-rust.md`](docs/production-rust.md).

## Release

Releases publish to crates.io from `.github/workflows/release.yml` using crates.io
Trusted Publishing. The `cctp` crate owner must configure this on crates.io
before pushing a release tag:

1. Open the `cctp` crate on crates.io.
2. Go to Settings -> Trusted Publishing.
3. Add a GitHub publisher with:
   - Repository owner: `suchapalaver`
   - Repository name: `cctp`
   - Workflow filename: `release.yml`
   - Environment: leave blank unless the GitHub workflow is updated to use one.

To verify the workflow without publishing, run the Release workflow manually from
GitHub Actions. The manual path runs tests, clippy, package listing, and
`cargo publish --dry-run`; it skips crates.io OIDC authentication and the final
publish step. The tag path is the only workflow path that exchanges GitHub's
OIDC token for a short-lived crates.io token.

To publish, bump `Cargo.toml`, commit the release, then push a `v*` tag. The tag
workflow exchanges GitHub's OIDC token for a short-lived crates.io token and runs
`cargo publish --locked`. After the first Trusted Publishing tag release
succeeds, remove the old `CARGO_REGISTRY_TOKEN` repository secret from GitHub.

## Usage

```sh
export ETHEREUM_RPC_URL="https://..."
export HYPEREVM_RPC_URL="https://..."

cctp bridge \
  --amount 10.25 \
  --recipient 0x0000000000000000000000000000000000000000
```

To preview the reverse route with a connected Trezor and the same RPCs:

```sh
cctp bridge --from hyperevm --to ethereum --amount 1 --dry-run
```

If the Trezor displays a PIN matrix, run the CLI in an interactive terminal.
For each digit of your PIN, find its position on the Trezor screen and enter
the corresponding position from the CLI's numbered grid. Input is hidden.
Press Enter with an empty input to cancel.

This route uses Circle-issued native USDC on HyperEVM and supports Standard
Transfer only. For a live transfer, the source account needs native USDC and
HYPE for gas. The Ethereum relay account needs ETH if it submits the mint.

For testnet validation, choose the testnet route explicitly and provide matching
testnet RPC endpoints:

```sh
export ETHEREUM_SEPOLIA_RPC_URL="https://..."
export BASE_SEPOLIA_RPC_URL="https://..."

cctp bridge \
  --from ethereum-sepolia \
  --to base-sepolia \
  --amount 1 \
  --dry-run
```

The testnet route defaults to Circle's Ethereum Sepolia USDC address
`0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238`. Use Circle's faucet for testnet
USDC and ensure the selected Trezor account has Sepolia ETH for gas. Add
Base Sepolia ETH to the fallback relay account if you want the CLI to recover
when permissionless relaying does not complete. Add `--self-relay` only when you
want to skip the relayer wait and submit the destination `receiveMessage`
transaction yourself immediately.

The CLI also loads `.env` from the current directory or a parent directory
before resolving configuration. Keep real RPC URLs in local `.env`;
`.env.example` documents the supported variable names and `.env` is ignored by
git.

By default this sends standard-finality CCTP v2 transactions. On routes that
support fast finality, pass `--fast`:

```sh
cctp bridge \
  --amount 10.25 \
  --fast
```

For fast transfers, the CLI fetches the live route fee from CCTP before any
signing prompt, prints the fee and cap in the bridge intent, and fails closed if
the fee cannot be resolved. When `--max-fee-usdc` is omitted, the CLI uses the
live fee plus a 20% buffer as the transaction `maxFee`.

To provide a manual cap, pass `--max-fee-usdc`. The CLI still fetches the live
fee first and rejects the run if the manual cap is below the current required
fee:

```sh
cctp bridge \
  --amount 10.25 \
  --fast \
  --max-fee-usdc 0.01
```

After attestation, the CLI checks for a destination mint immediately. By
default it checks up to 60 times, sleeping five seconds after each unused
result, including the last. That schedules five minutes of sleep plus RPC
time. Set `--receive-attempts` or `--receive-interval-secs` independently
to change the schedule. The bridge intent shows the schedule before signing.
When the wait starts, the CLI shows when to expect the next check. The interval
starts when the previous RPC call returns. A slow call can extend the wait.

With cctp-rs 9.1, Standard transfers to Ethereum can reach self-relay much
sooner than the previous 19 hours of scheduled waits. Only an exhausted
wait triggers automatic fallback. The fallback signer shown in the intent
pays destination gas if it submits a mint. If a receipt check fails, use
`status` with the existing burn hash before recovery. Do not burn again.

The fallback signer defaults to `--trezor-account`, but can be selected
independently with `--relay-trezor-account`.

Both flags select the zero-based address index `N` in `m/44'/60'/0'/0/N`,
not a different hardened account. The default index `0` is ETH address #1.
`--trezor-account 1` selects ETH address #2 at `m/44'/60'/0'/0/1`.
Use `--dry-run` and compare the full address with your wallet before signing.

To skip the relayer wait and self-relay immediately, add `--self-relay`.

Supported routes are explicit CLI catalog entries:

| From | To | Notes |
| --- | --- | --- |
| `ethereum` | `hyperevm` | Ethereum mainnet to HyperEVM CCTP v2. |
| `hyperevm` | `ethereum` | HyperEVM to Ethereum mainnet, Standard Transfer only. |
| `ethereum-sepolia` | `base-sepolia` | Explicit testnet route for dry-run and test-funds validation. |

Unsupported routes fail during config resolution before wallet initialization.

## HyperEVM, Not HyperCore

The CLI bridges between Ethereum mainnet and HyperEVM in either direction.
The bridge path is a normal EVM CCTP v2 transfer:
it does not build hook payloads, does not target a HyperCore forwarder, and does
not set a destination-caller requirement.

If HyperCore support is added later, it should use a separate route/workflow type
instead of extending the default HyperEVM workflow. That design needs to account
for hook payload construction, forwarder recipient/caller requirements, and
whether the shared `cctp-rs` layer should expose destination-caller control.

Before any signing prompt, the CLI verifies both RPC providers report the
expected chain IDs, resolves the CCTP contracts, and prints a bridge intent with
the active Trezor account roles, derivation paths, chain bindings, addresses,
amount, resolved fast-transfer fee and cap when applicable, approval spender,
destination MessageTransmitter, and relay policy. A live run requires typing
`CONFIRM` after reviewing that intent. Use `--dry-run` to render the same intent
without sending transactions, or `--yes` for explicit non-interactive
automation.

For script or agent consumption, pass `--output json`. JSON mode writes
newline-delimited reporter events to stdout and keeps confirmation prompts and
status messages on stderr:

```sh
cctp bridge \
  --amount 10.25 \
  --dry-run \
  --output json
```

The JSON stream includes a `bridge_intent` event with the route, signer,
recipient, amount, transfer mode, relay policy, provider checks, contracts, and
configuration provenance. Live runs emit `workflow_start`, then `burn_submitted`
with `data.burn_tx` as soon as the RPC returns the hash, before waiting for
a receipt. For relayer waits, `data.relay_policy.receive_polling` in the intent
contains `max_attempts`, `poll_interval_secs` and `scheduled_sleep_secs`.
Immediate self-relay omits this field.

After submission, `bridge_progress` events identify the burn in `data.burn_tx`.
The `data.stage` values distinguish `awaiting_attestation`, `waiting_for_relayer`,
`relay_wait_expired`, `relay_check_failed`, `preparing_mint` and `mint_submitted`.
The last includes `data.mint_tx` while the receipt is pending. A successful run
ends with `bridge_outcome`. Consumers should dispatch by event name and allow
additional progress events.

The bridge intent also prints provenance for high-impact configuration values,
including route, amount, recipient, wallet accounts, relay mode, fast mode, fee
cap, and RPC endpoint roles. RPC endpoints are redacted to scheme, port, and a
masked host suffix so API keys in host labels, paths, usernames, passwords, or
query strings are not shown. CLI diagnostics keep transaction hashes and the
failed operation while withholding raw provider errors. Verbose logging keeps
CLI and SDK progress events and filters out transport and signer traces.

## Check or finish an interrupted transfer

After a burn is submitted, **do not restart `bridge`**. It can burn USDC a
second time. Use the source **burn** hash, not the approval or mint hash.
With both RPC URLs configured, check the original route without a wallet:

```sh
cctp status --from hyperevm --to ethereum --burn-tx "$BURN_TX"
```

Use `--output json` for these status events:

- `awaiting_receipt`: check the hash and source chain, then retry status.
- `awaiting_attestation`: the burn has a receipt. Check back after Circle signs.
- `already_received`: the destination has consumed the message. No mint is needed.
- `ready_to_mint`: the destination accepted a simulation. You can wait for a
  relayer or pay destination gas to submit the mint yourself.

You can run `status` in a second terminal while `bridge` waits. If you choose
to self-relay a `ready_to_mint` burn, stop the waiting process first. Never run
two signing flows at once. If a mint was already submitted, check its receipt
and wait for it to resolve before considering a retry. A pending mint can
still appear as `ready_to_mint`.

For recovery, select the Trezor index that will pay destination gas:

```sh
cctp recover --from hyperevm --to ethereum --burn-tx "$BURN_TX" \
  --relay-trezor-account 0
```

Review the original amount, fee, recipient, destination contract, and gas payer
before typing `CONFIRM`. Recovery cannot change the recipient, approve tokens,
or submit another burn. It checks for a relayer again before minting. JSON mode
reports `recovery_intent`, `preparing_mint`, `mint_submitted` and `mint_confirmed` for a
self-relay. If interrupted again, use `status` with the original burn hash.

Both commands require an explicit route and use the same RPC flags, environment
variables, or `--config` file as `bridge`. Only direct, single-message native
USDC burns without hooks or a restricted destination caller are supported.
RPC failures, reverted burns, and mismatched or ambiguous messages are errors,
not pending transfers.

## Configuration

Configuration is treated as a service boundary. Raw CLI/env input is resolved
once into a validated `BridgeConfig`; execution code consumes that immutable
config instead of reading flags or environment variables directly.

Precedence is:

1. CLI flags.
2. Environment variables for RPC URLs: `ETHEREUM_RPC_URL`,
   `HYPEREVM_RPC_URL`, `ETHEREUM_SEPOLIA_RPC_URL`, and
   `BASE_SEPOLIA_RPC_URL`.
3. TOML config file passed with `--config`.
4. Built-in defaults for route, wallet, account, relay mode, and transfer mode.

`amount` and the RPC fields for the selected route must be supplied by CLI, env,
or config file. The default production route requires `ethereum_rpc` and
`hyperevm_rpc`. Example:

```toml
amount = "10.25"
ethereum_rpc = "https://..."
hyperevm_rpc = "https://..."
recipient = "0x0000000000000000000000000000000000000000"
trezor_account = 0
fast = false
self_relay = false
dry_run = false
output = "human"
```

The explicit testnet route uses route-specific RPC fields:

```toml
from = "ethereum-sepolia"
to = "base-sepolia"
amount = "1"
ethereum_sepolia_rpc = "https://..."
base_sepolia_rpc = "https://..."
dry_run = true
```

Run with:

```sh
cctp bridge --config cctp.toml --amount 25
```

Local config files can contain RPC URLs with API keys. Keep those files local:
`cctp.toml`, `cctp.local.toml`, `*.local.toml`, `.env`, and `.env.*` are ignored
by git. Commit only sanitized examples.

Domain primitives are shared with `cctp-rs` where they belong. The CLI route
catalog decides which `CctpV2Route` values this application supports, and
`UsdcAmount` handles six-decimal USDC amount parsing. Adding another supported
route should be localized to the catalog, config tests, and this documentation.
Wallet backends, RPC endpoints, dry-run behavior, and relay policy stay in the
CLI because they are application concerns.
