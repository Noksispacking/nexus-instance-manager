use nim_core::protocol::{
    PROTOCOL_VERSION, Request, Response, ServiceInfo, read_message, write_message,
};

use crate::pipe::{self, ConnectError, PipeStream};

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error("lost the connection to the NIM service: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Refused(String),
    #[error(
        "the NIM service speaks protocol {service} and this program protocol {client}: \
         install the same version of both"
    )]
    ProtocolMismatch { service: u32, client: u32 },
    #[error("unexpected reply from the NIM service")]
    Unexpected,
    /// No answer within the time given (`Client::call_within`); the connection
    /// is no longer usable.
    #[error("the NIM service is not answering (no reply in {} s)", .0.as_secs())]
    NotAnswering(std::time::Duration),
}

/// A connection to the service after the protocol handshake.
pub struct Client {
    stream: PipeStream,
    pub info: ServiceInfo,
}

impl Client {
    /// # Errors
    ///
    /// `ClientError::Connect` when the service's pipe cannot be opened, `Io` when the
    /// greeting cannot be sent or read, `ProtocolMismatch` when the service speaks
    /// another protocol version, and `Refused` or `Unexpected` when it answers
    /// otherwise.
    pub fn connect(client: &str) -> Result<Self, ClientError> {
        let mut stream = pipe::connect(nim_core::PIPE_NAME, 2_000)?;
        let hello = Request::Hello {
            protocol: PROTOCOL_VERSION,
            client: client.into(),
        };
        // A service that refuses this user says so and hangs up without reading: the
        // greeting may fail, and its answer still be there.
        let greeted = write_message(&mut stream, &hello);
        let answer = read_message(&mut stream);
        if answer.is_err() {
            greeted?;
        }
        match answer? {
            Response::Hello(info) => Ok(Self { stream, info }),
            Response::ProtocolMismatch { service, client } => {
                Err(ClientError::ProtocolMismatch { service, client })
            }
            Response::Error { message } => Err(ClientError::Refused(message)),
            _ => Err(ClientError::Unexpected),
        }
    }

    /// Sends a request. A `Response::Error` from the service becomes `ClientError::Refused`.
    ///
    /// # Errors
    ///
    /// `Io` when the pipe breaks, `Refused` when the service answers with an error.
    pub fn call(&mut self, request: &Request) -> Result<Response, ClientError> {
        write_message(&mut self.stream, request)?;
        match read_message(&mut self.stream)? {
            Response::Error { message } => Err(ClientError::Refused(message)),
            response => Ok(response),
        }
    }

    /// `call`, given up after `within`: then `ClientError::NotAnswering`, and the
    /// connection is not to be used again (a late reply may still arrive on it).
    ///
    /// # Errors
    ///
    /// As [`Client::call`], and `NotAnswering` when no answer came within `within`.
    pub fn call_within(
        &mut self,
        request: &Request,
        within: std::time::Duration,
    ) -> Result<Response, ClientError> {
        let started = std::time::Instant::now();
        let deadline = self.stream.deadline(within);
        let result = self.call(request);
        drop(deadline);
        match result {
            Err(ClientError::Io(_)) if started.elapsed() >= within => {
                Err(ClientError::NotAnswering(within))
            }
            other => other,
        }
    }
}
