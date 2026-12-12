# approval-http

The approvals port over HTTP. An operator signs a decision, the endpoint turns it into an
`approval.decided` [`contracts`](../contracts) envelope and publishes it to the message broker.
It reaches the node as every fact does, through [`facts-nats`](../facts-nats) and the inbox,
which admits it once. The endpoint holds no approval state and decides nothing: controls refuses
a decision for a request that is unknown, expired, withdrawn or not the principal's to make.

## The request

`POST /approvals` with two headers and a JSON body:

| | |
|---|---|
| `approval-credential` | the `name` of a configured credential |
| `approval-signature` | base64 of the Ed25519 signature of the exact body bytes |

```json
{"version": 1, "request_id": "approval-1", "approved": true, "scope": {"scope": "node"},
 "nonce": "4f9c2a7e1b8d4c35", "signed_at_ms": 1700000000000, "expires_at_ms": 1700000030000,
 "valid_until_ms": 1700003600000}
```

- `request_id` and `scope` are those of the approval request the node published. A scope is
  written as in `controls.principals`.
- `nonce` is 16 to 64 characters, new for every request.
- The request is accepted while `expires_at_ms` is ahead and `signed_at_ms` is at most
  `approval.max_age` old (and at most 5 seconds ahead of the endpoint's clock).
- `valid_until_ms` is optional: the time until which the decision is valid. Without it the
  decision is valid for `approval.validity` after `signed_at_ms`. It is not bounded by
  `approval.max_age`; the node ends a grant at the earlier of it and the approval request's own
  expiry (`controls.approval_ttl`).

Make a key and sign with OpenSSL 3:

```sh
openssl genpkey -algorithm ed25519 -out operator.pem
openssl pkey -in operator.pem -pubout -outform DER | tail -c 32 | base64 > operator.pub
curl http://127.0.0.1:8471/approvals --data-binary @request.json \
  -H 'approval-credential: operator-a' \
  -H "approval-signature: $(openssl pkeyutl -sign -rawin -inkey operator.pem -in request.json | base64 -w0)"
```

## Answers

| Status | Body | Meaning |
|---|---|---|
| 200 | `{"id": "approval-…"}` | the broker stored the envelope; the node has not yet judged it |
| 401 | `{"error": "unauthorised"}` | the request is refused, whatever the cause |
| 503 | `{"error": "not published"}` | not confirmed: sign a new request |
| 503 | `{"error": "busy"}` | too many recent requests to remember another |

A request is good for one attempt. Signing a new one after `not published` is safe: if the first
envelope did arrive, controls takes a repeated equal decision as one.

Nonces are kept in memory, for each credential up to 4096 at a time: a credential at its limit is
answered `busy`, and the others are not held back by it. After a restart a request still young enough is accepted again; it
makes the same envelope with the same id, which the inbox admits once.

## Use

```rust,no_run
use approval_http::{Endpoint, Settings};
use clock::RealClock;
use facts_nats::NatsPublisher;

async fn run(settings: &Settings) -> Result<(), Box<dyn std::error::Error>> {
    let broker = &settings.broker;
    let publisher =
        NatsPublisher::connect(&broker.urls, broker.user.as_deref(), broker.secret_file.as_deref())
            .await?;
    let endpoint = Endpoint::new(settings, publisher, RealClock::new())?;
    let listener = tokio::net::TcpListener::bind(endpoint.listen()).await?;
    endpoint.serve(listener, std::future::pending()).await?;
    Ok(())
}
```

Request ages are judged by the clock you pass. `RealClock` is anchored once, when it is made, and
does not follow later corrections of the wall clock.

On the node's side, list the endpoint in `facts.publishers` and pass its deliveries to
`approval_http::approval_input` in your translation:

```rust
# use approval_http::approval_input;
# use contracts::Envelope;
# use inbox::PoisonReason;
# use node::{Input, SourceTag};
const APPROVALS: SourceTag = SourceTag::new(9);

fn translate(from: SourceTag, envelope: &Envelope) -> Result<Input, PoisonReason> {
    if from == APPROVALS {
        return approval_input(APPROVALS, from, envelope);
    }
    // Your connector's facts.
    Err(PoisonReason::UnknownType)
}
```

## Security

- **The broker must enforce the subject.** Whoever can publish on the endpoint's subject can
  approve: give the endpoint its own broker account, and no other account that right.
- The endpoint serves plain HTTP and listens on loopback only: `serve` refuses any other
  listener. To reach it from elsewhere, put a TLS proxy in front.
- It stores only public keys. A key file that others can write is refused, and so are a public key
  of small order (the all-zero key among them) and one key under two credentials. A signed body
  names no endpoint, so give each endpoint and each node its own keys.
- The node's `controls.principals` still decides what a principal tag may do.

Settings are in the root README's configuration reference (`approval.*`).
