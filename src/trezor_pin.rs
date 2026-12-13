use std::io;

use trezor_client::{
    PinMatrixRequestType, Trezor,
    protos::{Cancel, EthereumGetAddress, Failure, MessageType, PinMatrixAck, PinMatrixRequest},
    transport::ProtoMessage,
};

const PIN_PROMPT: &str = "Match your PIN digits to their positions on the Trezor screen.\n\
    Use this position grid (do not type the digits shown on the Trezor):\n\
    7 8 9\n4 5 6\n1 2 3\nPIN positions (hidden; empty to cancel): ";

#[derive(Debug, thiserror::Error)]
pub(crate) enum TrezorPinError {
    #[error("failed to communicate with Trezor during PIN entry")]
    Transport(#[from] trezor_client::Error),
    #[error("Trezor PIN entry requires an interactive terminal")]
    Terminal(#[source] io::Error),
    #[error("Trezor PIN entry cancelled")]
    Cancelled,
    #[error("Trezor PIN positions must be 1 to 50 digits from 1 to 9")]
    InvalidPositions,
    #[error("Trezor returned an invalid PIN response")]
    InvalidResponse,
    #[error("Trezor did not accept the PIN")]
    Rejected(#[source] trezor_client::Error),
    #[error("unexpected Trezor response during PIN entry: {0:?}")]
    UnexpectedResponse(MessageType),
}

pub(crate) fn unlock_for_address_read() -> Result<(), TrezorPinError> {
    let mut client = trezor_client::unique(false)?;
    client.init_device(None)?;

    // This address read unlocks the device. Alloy still derives the selected signer.
    let mut request = EthereumGetAddress::new();
    request.address_n = vec![0x8000_002c, 0x8000_003c, 0x8000_0000, 0, 0];
    let response = client.call_raw(request)?;
    if response.message_type() != MessageType::MessageType_PinMatrixRequest {
        return finish_address_read(&mut client, response);
    }

    let request: PinMatrixRequest = match response.into_message() {
        Ok(request) => request,
        Err(error) => {
            cancel(&mut client);
            return Err(trezor_client::Error::from(error).into());
        }
    };
    if !request.has_type() || request.type_() != PinMatrixRequestType::PinMatrixRequestType_Current
    {
        cancel(&mut client);
        return Err(TrezorPinError::InvalidResponse);
    }

    let positions = rpassword::prompt_password(PIN_PROMPT)
        .map_err(TrezorPinError::Terminal)
        .and_then(|positions| {
            validate_positions(&positions)?;
            Ok(positions)
        });
    let positions = match positions {
        Ok(positions) => positions,
        Err(error) => {
            cancel(&mut client);
            return Err(error);
        }
    };

    let mut ack = PinMatrixAck::new();
    ack.set_pin(positions);
    // The typed client call traces whole messages, including the PIN acknowledgment.
    let response = client.call_raw(ack)?;
    finish_address_read(&mut client, response)
}

fn finish_address_read(client: &mut Trezor, response: ProtoMessage) -> Result<(), TrezorPinError> {
    match response.message_type() {
        MessageType::MessageType_EthereumAddress => Ok(()),
        MessageType::MessageType_PassphraseRequest => {
            // Leave passphrase handling to Alloy when it opens the signer.
            let _response = client.call_raw(Cancel::new())?;
            Ok(())
        }
        MessageType::MessageType_Failure => {
            let failure: Failure = response
                .into_message()
                .map_err(trezor_client::Error::from)?;
            Err(TrezorPinError::Rejected(
                trezor_client::Error::FailureResponse(failure),
            ))
        }
        message_type => {
            cancel(client);
            Err(TrezorPinError::UnexpectedResponse(message_type))
        }
    }
}

fn cancel(client: &mut Trezor) {
    if let Err(error) = client.call_raw(Cancel::new()) {
        eprintln!("Failed to cancel the Trezor PIN request: {error}");
    }
}

fn validate_positions(positions: &str) -> Result<(), TrezorPinError> {
    if positions.is_empty() {
        Err(TrezorPinError::Cancelled)
    } else if positions.len() > 50
        || !positions
            .bytes()
            .all(|digit| (b'1'..=b'9').contains(&digit))
    {
        Err(TrezorPinError::InvalidPositions)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_matrix_positions_before_sending_them_to_the_device() {
        assert!(validate_positions("789123").is_ok());
        assert!(matches!(
            validate_positions(""),
            Err(TrezorPinError::Cancelled)
        ));
        for invalid in ["0", "1 2", "12a", &"1".repeat(51)] {
            assert!(matches!(
                validate_positions(invalid),
                Err(TrezorPinError::InvalidPositions)
            ));
        }
    }
}
