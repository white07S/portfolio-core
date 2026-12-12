# notify-http

A destination of the journal's delivery projection that posts one JSON document per notice to a
configured URL. The node never waits for it: the delivery projection keeps each obligation, so
a failing receiver delays only its own progress.

- **Stable id.** `notice_id(stream, seq)` names a notice by its stream and journal position. A
  repeat of the same record has the same id, in the body (`id`) and in the `Idempotency-Key`
  header. Delivery is at least once; the receiver deduplicates by that id.
- **Allow-listed document.** `id`, `severity`, `source`, `code`, `scope` (`kind`, plus the
  strategy number or instrument id), and `correlation` (command, client order and execution
  ids). An account scope names only its kind. A `hold_placed` or `hold_released` notice
  also carries `hold_reason` in the journal's format, for example `"operator"` or
  `{"finding":{"control":4,"number":3}}`. A `hold_placed` notice is `critical` for a halt
  and `warning` for a reduce-only restriction. Every `hold_released` notice is `info`.
- **Failure.** `Notifier::post` returns `PostError::Status`, `Timeout` or `Transport` and never
  retries; the caller keeps the obligation and posts again with the same id. A redirect is a
  failure, not followed. Errors carry no body, header or URL.
- **Credential.** With `notify.token_file` the token in that file is sent as `Authorization:
  Bearer <token>`, read once when the `Notifier` is built (a file readable by group or others is refused) and never shown in errors or `Debug`.
- **Minimum severity.** A notice below `notify.min_severity` is not sent and returns
  `Posted::BelowMinimum`. Set `notify.min_severity` to `info` to receive releases.
- **Transport.** `https`, or `http` only to a loopback address; anything else is refused when the
  `Notifier` is built.

Settings are in the root README's configuration reference (`notify.url`, `notify.timeout`,
`notify.min_severity`, `notify.token_file`). The crate is an adapter: no node crate depends on it.
