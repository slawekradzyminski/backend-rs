//! The `jms` email transport: Artemis over AMQP 1.0 (`fe2o3-amqp`), as the sibling Rust services
//! reach the broker. Java's `JmsTemplate` used the core protocol, which has no Rust client; the
//! broker's default acceptor (61616) also speaks AMQP, so `spring.artemis.broker-url`, user and
//! password are reused.
//!
//! What a consumer of the anycast queue `email` receives is unchanged: a durable message whose
//! body is the JSON text (an AMQP string value, a JMS `TextMessage` for a core consumer), the
//! string property `_awesome_` with the `EmailDto` class name, a message id and a timestamp.

use std::time::Duration;

use fe2o3_amqp::connection::ConnectionHandle;
use fe2o3_amqp::sasl_profile::SaslProfile;
use fe2o3_amqp::session::SessionHandle;
use fe2o3_amqp::types::messaging::{
    ApplicationProperties, Header, Message, Outcome, Properties, Target,
};
use fe2o3_amqp::types::primitives::{Array, Symbol, Timestamp};
use fe2o3_amqp::{Connection, Sender, Session};
use tokio::sync::Mutex;

use crate::config::ArtemisConfig;

pub(crate) const TYPE_ID_PROPERTY: &str = "_awesome_";
/// `object.getClass().getName()` of the converted payload.
pub(crate) const EMAIL_TYPE_ID: &str = "com.awesome.testing.dto.email.EmailDto";
const TIMEOUT: Duration = Duration::from_secs(10);

/// `host` and `port` of an Artemis core URL (`tcp://host:port[?params]`, the first of a list).
#[must_use]
pub(crate) fn broker_address(url: &str) -> (String, u16) {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.trim_start_matches('(');
    let first = rest
        .split([',', '?', ')', '/'])
        .next()
        .unwrap_or("localhost:61616");
    match first.rsplit_once(':') {
        Some((host, port)) => (
            host.trim_matches(['[', ']']).to_owned(),
            port.parse().unwrap_or(61616),
        ),
        None => (first.to_owned(), 61616),
    }
}

struct Link {
    connection: ConnectionHandle<()>,
    session: SessionHandle<()>,
    sender: Sender,
}

/// The producer of one destination: a connection opened on the first send and reopened after a
/// failure (Java's pooled connection factory does the same).
pub(crate) struct EmailProducer {
    host: String,
    port: u16,
    user: String,
    password: String,
    link: Mutex<Option<Link>>,
}

impl EmailProducer {
    #[must_use]
    pub(crate) fn new(config: &ArtemisConfig) -> Self {
        let (host, port) = broker_address(&config.broker_url);
        EmailProducer {
            host,
            port,
            user: config.user.clone(),
            password: config.password.expose().to_owned(),
            link: Mutex::new(None),
        }
    }

    async fn connect(&self, destination: &str) -> Result<Link, String> {
        let url = format!("amqp://{}:{}", self.host, self.port);
        let connecting = Connection::builder()
            .container_id(format!("backend-email-{}", uuid::Uuid::new_v4()))
            .sasl_profile(SaslProfile::Plain {
                username: self.user.clone(),
                password: self.password.clone(),
            })
            .open(url.as_str());
        let mut connection = tokio::time::timeout(TIMEOUT, connecting)
            .await
            .map_err(|_| format!("Timed out connecting to {url}"))?
            .map_err(|error| format!("Cannot connect to {url}: {error}"))?;
        let mut session = Session::begin(&mut connection)
            .await
            .map_err(|error| format!("Cannot open a session on {url}: {error}"))?;
        let target = Target::builder()
            .address(destination.to_owned())
            .capabilities(Array::from(vec![Symbol::from("queue")]))
            .build();
        let sender = Sender::builder()
            .name(format!("email-{}", uuid::Uuid::new_v4()))
            .target(target)
            .attach(&mut session)
            .await
            .map_err(|error| format!("Cannot attach to queue {destination}: {error}"))?;
        Ok(Link {
            connection,
            session,
            sender,
        })
    }

    /// `convertAndSend(destination, text)`; returns once the broker accepted the message.
    pub(crate) async fn send(&self, destination: &str, body: String) -> Result<(), String> {
        let mut guard = self.link.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect(destination).await?);
        }
        let Some(link) = guard.as_mut() else {
            return Err("No broker link".into());
        };
        let message = Message::builder()
            .header(Header {
                durable: true,
                ..Header::default()
            })
            .properties(
                Properties::builder()
                    .message_id(format!("ID:{}", uuid::Uuid::new_v4()))
                    .creation_time(Timestamp::from_milliseconds(
                        chrono::Utc::now().timestamp_millis(),
                    ))
                    .build(),
            )
            .application_properties(
                ApplicationProperties::builder()
                    .insert(TYPE_ID_PROPERTY, EMAIL_TYPE_ID)
                    .build(),
            )
            .value(body)
            .build();
        let failure = match tokio::time::timeout(TIMEOUT, link.sender.send(message)).await {
            Ok(Ok(Outcome::Accepted(_))) => return Ok(()),
            Ok(Ok(other)) => format!("The broker did not accept the message: {other:?}"),
            Ok(Err(error)) => format!("Send failed: {error}"),
            Err(_) => "Timed out waiting for the broker".to_owned(),
        };
        if let Some(mut broken) = guard.take() {
            let _ = broken.sender.close().await;
            let _ = broken.session.end().await;
            let _ = broken.connection.close().await;
        }
        Err(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_urls_give_the_acceptor() {
        assert_eq!(
            broker_address("tcp://activemq:61616"),
            ("activemq".into(), 61616)
        );
        assert_eq!(
            broker_address("tcp://broker:1234?ha=true"),
            ("broker".into(), 1234)
        );
        assert_eq!(broker_address("(tcp://a:1,tcp://b:2)"), ("a".into(), 1));
        assert_eq!(broker_address("tcp://host"), ("host".into(), 61616));
    }

    #[test]
    fn broker_urls_without_scheme_or_with_ipv6_hosts() {
        assert_eq!(broker_address("broker:5672"), ("broker".into(), 5672));
        assert_eq!(broker_address("tcp://[::1]:61617"), ("::1".into(), 61617));
        assert_eq!(
            broker_address("tcp://host:notaport"),
            ("host".into(), 61616)
        );
        assert_eq!(broker_address("tcp://host/path"), ("host".into(), 61616));
        assert_eq!(broker_address(""), (String::new(), 61616));
    }
}
