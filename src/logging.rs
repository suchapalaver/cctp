use std::io;

use tracing::Subscriber;
use tracing_subscriber::{
    EnvFilter, filter::filter_fn, fmt::MakeWriter, prelude::*, util::TryInitError,
};

const DEFAULT_LOG_FILTER: &str = "info,cctp_rs=info";

pub(crate) fn init() -> Result<(), TryInitError> {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    subscriber(filter, io::stderr).try_init()
}

fn subscriber(
    filter: EnvFilter,
    writer: impl for<'a> MakeWriter<'a> + Send + Sync + 'static,
) -> impl Subscriber + Send + Sync {
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .finish()
        // Dependency spans can include RPC hosts, request bodies or wallet sessions.
        // SDK errors can also carry the full provider URL. Keep progress events.
        .with(filter_fn(|meta| {
            matches!(meta.target().split("::").next(), Some("cctp" | "cctp_rs"))
                && !meta.fields().iter().any(|field| {
                    matches!(
                        field.name(),
                        "error" | "original_error" | "response_body" | "url"
                    )
                })
        }))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn wallet_and_rpc_data_stay_private_even_with_verbose_filters() -> io::Result<()> {
        for directive in [
            DEFAULT_LOG_FILTER,
            "trace",
            "info,alloy_signer_trezor::signer=trace,trezor_client=trace,trezor_client::client=trace",
        ] {
            let (reader, writer) = io::pipe()?;
            let logs = subscriber(EnvFilter::new(directive), Mutex::new(writer));
            tracing::subscriber::with_default(logs, || {
                let _span = tracing::info_span!(
                    target: "alloy_signer_trezor::signer", "new", session_id = "private-session"
                )
                .entered();
                tracing::info!(target: "alloy_signer_trezor::signer", "private-return");
                tracing::warn!(target: "trezor_client", "private-transport");
                tracing::trace!(target: "trezor_client::client", "private-payload");
                tracing::debug!(target: "alloy_transport_http", host = "private-host");
                tracing::error!(target: "cctp_rs::bridge", error = "private-rpc");
                tracing::info!(target: "cctp_rs::bridge", original_error = "private-race");
                tracing::info!(target: "cctp_rs", "bridge progress");
            });

            let output = io::read_to_string(reader)?;
            assert!(output.contains("bridge progress"), "{directive}");
            assert!(!output.contains("private-"), "{directive}: {output}");
        }
        Ok(())
    }
}
