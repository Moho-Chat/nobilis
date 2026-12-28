use futures::{
    channel::{
        mpsc::{self, Sender},
        oneshot,
    },
    prelude::*,
};
use prost::Message;

pub use crate::{
    configuration::ServiceCredentials,
    proto::{
        web_socket_message, Envelope, WebSocketMessage,
        WebSocketRequestMessage, WebSocketResponseMessage,
    },
};

use crate::{
    push_service::ServiceError,
    websocket::{self, SignalWebSocket},
};

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum Incoming {
    /// moho: with the acknowledgement Signal is waiting for, to be given once the envelope has been dealt with.
    Envelope(Envelope, Acknowledgement),
    QueueEmpty,
}

/// moho: the answer that lets Signal forget an envelope. Upstream gave it as soon as the envelope was read off the
/// socket, so one still being decrypted when the process died was lost for good. Dropped without being given, Signal
/// keeps the envelope and delivers it again on the next connection.
#[derive(Debug)]
pub struct Acknowledgement {
    responder: oneshot::Sender<WebSocketResponseMessage>,
    response: WebSocketResponseMessage,
}

impl Acknowledgement {
    /// Tells Signal the envelope has been dealt with. A connection that has ended meanwhile is no error: Signal will
    /// deliver the envelope again.
    pub fn acknowledge(self) {
        if self.responder.send(self.response).is_err() {
            tracing::debug!("an envelope could not be acknowledged: the connection has ended");
        }
    }
}

pub struct MessagePipe {
    ws: SignalWebSocket<websocket::Identified>,
}

impl MessagePipe {
    pub fn from_socket(ws: SignalWebSocket<websocket::Identified>) -> Self {
        MessagePipe { ws }
    }

    /// Return a SignalWebSocket for sending messages and other purposes beyond receiving messages.
    pub fn ws(&self) -> SignalWebSocket<websocket::Identified> {
        self.ws.clone()
    }

    /// Worker task that processes the websocket into Envelopes
    async fn run(
        mut self,
        mut sink: Sender<Result<Incoming, ServiceError>>,
    ) -> Result<(), mpsc::SendError> {
        let mut ws = self.ws.clone();
        let mut stream = ws
            .take_request_stream()
            .expect("web socket request handler not in use");

        while let Some((request, responder)) = stream.next().await {
            // WebsocketConnection::onMessage(ByteString)
            if let Some(env) =
                self.process_request(request, responder).await.transpose()
            {
                sink.send(env).await?;
            } else {
                tracing::trace!("got empty message in websocket");
            }
        }

        ws.return_request_stream(stream);

        Ok(())
    }

    async fn process_request(
        &mut self,
        request: WebSocketRequestMessage,
        responder: oneshot::Sender<WebSocketResponseMessage>,
    ) -> Result<Option<Incoming>, ServiceError> {
        // Java: MessagePipe::read
        let response = WebSocketResponseMessage::from_request(&request);

        // XXX Change the signature of this method to yield an enum of Envelope and EndOfQueue
        let result = if request.is_signal_service_envelope() {
            let envelope = match request.body.as_ref() {
                Some(body) => Envelope::decode(body.as_slice())
                    .map_err(ServiceError::from),
                None => Err(ServiceError::InvalidFrame {
                    reason: "request without body.",
                }),
            };
            let acknowledgement = Acknowledgement {
                responder,
                response,
            };
            return match envelope {
                Ok(envelope) => {
                    Ok(Some(Incoming::Envelope(envelope, acknowledgement)))
                },
                // moho: one that cannot be read never will be, so it is not asked for again.
                Err(error) => {
                    acknowledgement.acknowledge();
                    Err(error)
                },
            };
        } else if request.is_queue_empty() {
            Some(Incoming::QueueEmpty)
        } else {
            None
        };

        responder
            .send(response)
            .map_err(|_| ServiceError::WsClosing {
                reason: "could not respond to message pipe request",
            })?;

        Ok(result)
    }

    /// Returns the stream of `Envelope`s
    ///
    /// moho: an envelope is acknowledged by whoever takes it from the stream (see `Acknowledgement`).
    pub fn stream(self) -> impl Stream<Item = Result<Incoming, ServiceError>> {
        let (sink, stream) = mpsc::channel(1);

        let stream = stream.map(Some);
        let runner = self.run(sink).map(|e| {
            tracing::info!("sink was closed: {:?}", e);
            None
        });

        let combined = futures::stream::select(stream, runner.into_stream());
        combined.filter_map(|x| async { x })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn given() -> (Acknowledgement, oneshot::Receiver<WebSocketResponseMessage>)
    {
        let (responder, answer) = oneshot::channel();
        let request = WebSocketRequestMessage {
            id: Some(7),
            ..Default::default()
        };
        let response = WebSocketResponseMessage::from_request(&request);
        (
            Acknowledgement {
                responder,
                response,
            },
            answer,
        )
    }

    #[test]
    fn an_envelope_is_acknowledged_only_when_it_is_said_to_be_dealt_with() {
        let (acknowledgement, mut answer) = given();
        assert!(answer.try_recv().unwrap().is_none(), "nothing said yet");
        acknowledgement.acknowledge();
        assert_eq!(answer.try_recv().unwrap().unwrap().id, Some(7));
        // Dropped: nothing is said, and Signal keeps the envelope.
        let (acknowledgement, mut answer) = given();
        drop(acknowledgement);
        assert!(answer.try_recv().is_err());
    }
}
