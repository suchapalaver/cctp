//! Binary entrypoint for the `cctp` command.

use std::fmt;

use alloy::transports::TransportError;
use cctp_rs::CctpError;

#[tokio::main]
async fn main() -> Result<(), CliError> {
    cctp::run().await.map_err(CliError)
}

// Rust prints a failed main result using Debug. Keep operation context and
// transaction hashes, but stop before provider errors can echo credentials.
struct CliError(eyre::Report);

impl fmt::Debug for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, cause) in self.0.chain().enumerate() {
            if index > 0 {
                write!(f, "\n  ")?;
            }
            if cause.is::<TransportError>()
                || cause.is::<reqwest::Error>()
                || cause.is::<alloy::contract::Error>()
                || matches!(
                    cause.downcast_ref::<CctpError>(),
                    Some(CctpError::Rpc(_) | CctpError::Network(_) | CctpError::Contract(_))
                )
            {
                return f
                    .write_str("Network or contract request failed. Provider details withheld.");
            }
            let message = cause.to_string();
            if message.contains("://") {
                return f.write_str("Details containing a URL withheld.");
            }
            f.write_str(&message)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_preserves_recovery_context_and_hides_provider_details() {
        let cause: TransportError = TransportError::local_usage_str("private provider response");
        let report = eyre::Report::new(cause)
            .wrap_err("mint 0x123 confirmation failed")
            .wrap_err("burn 0x456 submitted");
        let rendered = format!("{:?}", CliError(report));
        assert!(rendered.contains("mint 0x123"));
        assert!(rendered.contains("burn 0x456"));
        assert!(!rendered.contains("private"));
        let wrapped = eyre::eyre!("request failed at https://example.test/private");
        assert!(!format!("{:?}", CliError(wrapped)).contains("private"));
    }
}
