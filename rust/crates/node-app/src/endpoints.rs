//! The signed endpoints of the full profile, each on its own listener with its own broker
//! account. The node gives them its clock and a publisher, no state and no decision: what they
//! publish comes back to it through the inbound.

use facts_nats::NatsPublisher;
use signed_http::{BrokerSettings, Publish};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::runner::SharedClock;
use crate::{ConfigError, Error, facts};

/// Both endpoints built and their listeners bound, nothing served yet.
pub(crate) struct Bound<P> {
    approval: (approval_http::Endpoint<P, SharedClock>, TcpListener),
    operator: (operator_http::Endpoint<P, SharedClock>, TcpListener),
}

impl Bound<NatsPublisher> {
    /// Connect each endpoint's own publisher and bind its listener. The errors name the setting
    /// at fault and carry neither an address nor a secret.
    pub(crate) async fn connect(
        approval: &approval_http::Settings,
        operator: &operator_http::Settings,
        clock: SharedClock,
    ) -> Result<Self, Error> {
        let publishers = [
            publisher(
                &approval.broker,
                "approval.broker.secret_file",
                "approval.broker.urls",
            )
            .await?,
            publisher(
                &operator.broker,
                "operator.broker.secret_file",
                "operator.broker.urls",
            )
            .await?,
        ];
        Self::bind(approval, operator, publishers, clock).await
    }
}

async fn publisher(
    broker: &BrokerSettings,
    secret: &'static str,
    urls: &'static str,
) -> Result<NatsPublisher, Error> {
    let file = broker.secret_file.as_deref();
    let connecting = NatsPublisher::connect(&broker.urls, broker.user.as_deref(), file);
    facts::reach(file, secret, urls, connecting).await
}

impl<P: Publish> Bound<P> {
    /// `publishers` are the approval endpoint's and the operator endpoint's, in that order.
    pub(crate) async fn bind(
        approval: &approval_http::Settings,
        operator: &operator_http::Settings,
        publishers: [P; 2],
        clock: SharedClock,
    ) -> Result<Self, Error> {
        let [approvals, operators] = publishers;
        let approval = approval_http::Endpoint::new(approval, approvals, clock.clone())
            .map_err(|e| ConfigError::Document(e.to_string()))?;
        let operator = operator_http::Endpoint::new(operator, operators, clock)
            .map_err(|e| ConfigError::Document(e.to_string()))?;
        let approvals = TcpListener::bind(approval.listen())
            .await
            .map_err(|_| Error::Listen("approval.listen"))?;
        let operators = TcpListener::bind(operator.listen())
            .await
            .map_err(|_| Error::Listen("operator.listen"))?;
        Ok(Self {
            approval: (approval, approvals),
            operator: (operator, operators),
        })
    }

    /// Where the approval endpoint and the operator endpoint listen.
    #[cfg(test)]
    pub(crate) fn addresses(&self) -> [std::net::SocketAddr; 2] {
        [&self.approval.1, &self.operator.1].map(|listener| listener.local_addr().unwrap())
    }

    /// Serve both on tasks of their own.
    pub(crate) fn serve(self) -> Tasks {
        let mut tasks = Tasks::default();
        let (endpoint, listener) = self.approval;
        let stopped = tasks.stopped();
        // An `Err` is a listener off loopback, which the settings refuse. Either way the task
        // ends, and that is what the supervisor sees.
        let approval = tasks.serving.spawn(async move {
            let _ = endpoint.serve(listener, stopped).await;
        });
        let (endpoint, listener) = self.operator;
        let stopped = tasks.stopped();
        let operator = tasks.serving.spawn(async move {
            let _ = endpoint.serve(listener, stopped).await;
        });
        #[cfg(test)]
        {
            tasks.aborts = vec![approval, operator];
        }
        #[cfg(not(test))]
        let _ = (approval, operator);
        tasks
    }
}

/// The serving tasks, none in a data-only node. Dropping them closes the listeners and every
/// connection.
#[derive(Default)]
pub(crate) struct Tasks {
    stop: watch::Sender<bool>,
    serving: JoinSet<()>,
    /// Ends one endpoint alone, in the order of `serve`.
    #[cfg(test)]
    pub(crate) aborts: Vec<tokio::task::AbortHandle>,
}

impl Tasks {
    fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stop = self.stop.subscribe();
        async move {
            // A dropped sender also ends the run.
            let _ = stop.wait_for(|stop| *stop).await;
        }
    }

    /// Ready only if an endpoint ends. Pending forever without endpoints.
    pub(crate) async fn failed(&mut self) -> Error {
        if self.serving.join_next().await.is_none() {
            std::future::pending::<()>().await;
        }
        Error::TaskEnded
    }

    /// Take no more connections. The open ones are finished.
    pub(crate) fn stop(&self) {
        self.stop.send_replace(true);
    }

    /// Let the open requests finish until `deadline`, then drop them.
    pub(crate) async fn join(&mut self, deadline: impl Future<Output = ()>) {
        tokio::select! {
            () = async { while self.serving.join_next().await.is_some() {} } => {}
            () = deadline => {}
        }
        self.serving.shutdown().await;
    }
}
