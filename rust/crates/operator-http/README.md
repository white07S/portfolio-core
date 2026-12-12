# operator-http

The operator port over HTTP. An operator signs a command, the endpoint turns it into an
`operator.command` [`contracts`](../contracts) envelope and publishes it to the message broker. It
reaches the node as every fact does, through [`facts-nats`](../facts-nats) and the inbox, which
admits it once, and becomes one of the node's operator inputs: halt, kill, cancel, reconcile or
release a hold. The endpoint holds no state of the node and decides nothing: the node's
`controls.principals` gives a principal its roles, and a command without its role changes nothing
and is journalled as refused.

It is the sibling of [`approval-http`](../approval-http) and is built the same way, on the rules
the two share ([`signed-http`](../signed-http)). It is a second endpoint, not a second route of the
first, so that each has its own broker account: the right to publish approvals and the right to
publish commands are given apart.

## The request

`POST /commands` with two headers and a JSON body:

| | |
|---|---|
| `operator-credential` | the `name` of a configured credential |
| `operator-signature` | base64 of the Ed25519 signature of the exact body bytes |

```json
{"version": 1, "command_id": "op-1", "nonce": "4f9c2a7e1b8d4c35",
 "signed_at_ms": 1700000000000, "expires_at_ms": 1700000030000,
 "command": {"release_hold": {"source": "kernel", "scope": "node", "reason": "startup"}}}
```

- `command_id` is the id the node records the command under. Use a new one for every command.
- `nonce` is 16 to 64 characters, new for every request.
- The request is accepted while `expires_at_ms` is ahead and `signed_at_ms` is at most
  `operator.max_age` old (and at most 5 seconds ahead of the endpoint's clock).
- `command` is one of the five, written as the node's journal writes them (a reconcile names its
  account as `scope`, as the journal does). A scope is `"node"`,
  `{"account": {"venue": "V1", "account": "A1"}}`, `{"strategy": 1}` or `{"instrument": "ACME"}`.

| Command | Fields |
|---|---|
| `halt` | `scope` |
| `kill` | `scope`: halt it and cancel its open orders |
| `cancel` | `client_order_id` |
| `reconcile` | `scope`: an account, `{"venue": "V1", "account": "A1"}` |
| `release_hold` | `source` (`validators`, `data`, `strategy`, `risk`, `controls`, `execution`, `portfolio` or `kernel`), `scope` and `reason` of the hold |

A hold's `reason` is `startup`, `strategy`, `operator`, `shutdown`, `kill`, `audit_log`,
`session_lost`, `ingress_gap`, `{"fault": "<code>"}`, `{"finding": {"control": 7, "number": null}}`
or `{"breach": {"rule": null}}`. The names are the node's, and a test keeps the two equal. An
unknown name or field refuses the request.

The principal is never in the request: it is the `principal_tag` of the credential that signed.
A credential may name only the scopes its settings list (`node` lets it name any), in `halt`,
`kill`, `reconcile` and `release_hold`; a cancel names an order, not a scope, and the node judges
whether the principal may cancel it.

Make a key and sign with OpenSSL 3:

```sh
openssl genpkey -algorithm ed25519 -out operator.pem
openssl pkey -in operator.pem -pubout -outform DER | tail -c 32 | base64 > operator.pub
curl http://127.0.0.1:8472/commands --data-binary @request.json \
  -H 'operator-credential: operator-a' \
  -H "operator-signature: $(openssl pkeyutl -sign -rawin -inkey operator.pem -in request.json | base64 -w0)"
```

## Answers

| Status | Body | Meaning |
|---|---|---|
| 200 | `{"id": "operator-…"}` | the broker stored the envelope; the node has not yet judged it |
| 401 | `{"error": "unauthorised"}` | the request is refused, whatever the cause |
| 503 | `{"error": "not published"}` | not confirmed: sign a new request |
| 503 | `{"error": "busy"}` | too many recent requests to remember another |

A request is good for one attempt. The envelope's id is a digest of the envelope, which holds the
signing time but no nonce. So **the same request sent again is the same delivery** (the same
envelope and id, which the inbox admits once), but **a command signed again at another time is
another delivery**: after `not published`, a new request signed at a later time has another id, and
if the first envelope did reach the broker after all, the node receives the command twice. A new
nonce at the same signing time makes the same envelope. The envelope carries the request's
`expires_at_ms`, so the node can judge the command's age itself.

Nonces are kept in memory, for each credential up to 4096 at a time, so that one credential cannot
keep another out; a credential at its limit is answered `busy`, the others are not. After a restart
a request still young enough is accepted again; it makes the same envelope with the same id, which
the inbox admits once.

### What the node does with a late command and with one it receives twice

The node's controls judge both, from what the envelope carries:

- **A late reconcile or release is refused.** The envelope holds the request's `expires_at_ms`. A
  reconcile or a release whose expiry is not after the time of the turn that reads it is not
  carried out: the node journals `OperatorRefused` with the reason `expired`. A release that the
  broker delivers late, because the link was down or the node was behind, releases nothing. One
  whose expiry lies further ahead than the node's `controls.command_lifetime_ms` (one hour by
  default) is refused with `lifetime_too_long`, so sign these with a short expiry.
- **A reconcile or a release is carried out at most once while it is valid.** The node remembers
  the `command_id`, content and expiry of each one it admits until that expiry. The same signed
  request again, however many envelopes carry it, changes nothing and is journalled as
  `duplicate`. The same id with another content or another expiry is a `conflict` (the code
  `duplicate_conflict`): **signing a command again under the same id is a conflict until the first
  has expired, and after that it is a new command, which the node takes.** So before signing again
  after `not published`, look at the node's holds, and send the *same* signed request when the
  first attempt may have arrived. The memory holds at most `controls.capacity.commands` ids; when
  it is full a reconcile or a release is refused with `capacity_reached`.
- **A command is remembered when it is admitted, not when it has had an effect.** A release that
  its own conditions refuse, or that names no hold, stays remembered, and the same command again is
  a `duplicate` that judges nothing: a late copy must not release at a time its signer did not
  choose. To try again, send a new command id.
- A halt, a kill and a cancel are judged by their role alone and are carried out whenever they
  arrive, however late: the endpoint has already answered that they were published, and a kill the
  node dropped would be recorded as a fact nobody is sent. They are not remembered either:
  repeating them is harmless, and they are never refused for want of room.

Give a command the shortest `expires_at_ms` that suits it.

## Use

```rust,no_run
use clock::RealClock;
use facts_nats::NatsPublisher;
use operator_http::{Endpoint, Settings};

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
`operator_http::operator_input` in your translation:

```rust
# use contracts::Envelope;
# use inbox::PoisonReason;
# use node::{Input, SourceTag};
# use operator_http::operator_input;
const OPERATORS: SourceTag = SourceTag::new(8);

fn translate(from: SourceTag, envelope: &Envelope) -> Result<Input, PoisonReason> {
    if from == OPERATORS {
        return operator_input(OPERATORS, from, envelope);
    }
    // Your connector's facts.
    Err(PoisonReason::UnknownType)
}
```

A command from another publisher, another event from this one, or a command whose names the node
does not know is refused.

## Security

- **The broker must enforce the subject.** Whoever can publish on the endpoint's subject can halt,
  cancel and release holds: give the endpoint its own broker account, and no other account that
  right. It is not the account of `approval-http`.
- **Give each endpoint and each node its own keys.** A signed body names no endpoint and no node,
  so a request signed for one is valid at every endpoint that holds the key. A public key of small
  order (the all-zero key among them) is refused at start, as is one key under two credentials.
- The endpoint serves plain HTTP and listens on loopback only: `serve` refuses any other
  listener. To reach it from elsewhere, put a TLS proxy in front.
- It stores only public keys. A key file that others can write is refused.
- The node's `controls.principals` still decides what a principal tag may do.

Settings are in the root README's configuration reference (`operator.*`).
